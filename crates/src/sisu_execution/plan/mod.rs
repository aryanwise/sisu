use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::sisu_execution::ast::{inspect_file_symbols, inspect_imported_symbols};
use crate::sisu_execution::{
    ExecutionLlm, ExecutionPhase, extract_json_block,
    format_raw_response_preview, is_path_locked, normalize_rel_path,
};
use crate::sisu_search::{PlanHit, SearchFilter, SisuSearchEngine};
use crate::sisu_specs::prompts::{
    ModelPromptProfile, plan_phase_guidance, replan_correction_guidance,
};
use crate::sisu_specs::workspace_state::{WorkspaceSpec, WorkspaceState, save_workspace_state};

/// Configuration controlling bounded milestone planning and Plan-mode retrieval.
#[derive(Debug, Clone)]
pub struct PlanConfig {
    /// Maximum number of milestones permitted in a single execution plan.
    pub max_milestones: usize,
    /// Number of lightweight metadata hits requested from `sisu_search::plan_lookup`.
    pub plan_top_k: usize,
    /// Maximum bounded re-plan retries when JSON parsing or `validate_plan` rejects a plan.
    pub max_replan_retries: usize,
}

impl Default for PlanConfig {
    fn default() -> Self {
        Self {
            max_milestones: 8,
            plan_top_k: 6,
            max_replan_retries: 1,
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
    /// Locally declared symbols that MUST exist with non-stub bodies in `target_files` before advancing.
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
    #[serde(default)]
    pub replan_attempts: usize,
}

/// Deterministic failure reason emitted by [`validate_plan`] / [`validate_plan_with_context`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanGateViolation {
    EmptyPlan,
    TooManyMilestones {
        count: usize,
        max: usize,
    },
    EmptyMilestoneId {
        index: usize,
    },
    DuplicateMilestoneId {
        id: String,
    },
    EmptyTargetFiles {
        milestone_id: String,
    },
    EmptyExpectedSymbols {
        milestone_id: String,
    },
    InvalidOrLockedTargetPath {
        milestone_id: String,
        path: String,
        reason: String,
    },
    ImportedExpectedSymbol {
        milestone_id: String,
        symbol: String,
        file: String,
        local_declarations: Vec<String>,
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
                write!(
                    f,
                    "milestone '{milestone_id}' must declare at least one target_file"
                )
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
            Self::ImportedExpectedSymbol {
                milestone_id,
                symbol,
                file,
                local_declarations,
            } => {
                if local_declarations.is_empty() {
                    write!(
                        f,
                        "milestone '{milestone_id}' lists imported symbol '{symbol}' from '{file}' in expected_symbols; list ONLY locally declared classes, functions, structs, or enums"
                    )
                } else {
                    write!(
                        f,
                        "milestone '{milestone_id}' lists imported symbol '{symbol}' from '{file}' in expected_symbols; list ONLY locally declared symbols (e.g. {})",
                        local_declarations.join(", ")
                    )
                }
            }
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
/// Plan-mode metadata retrieval (`sisu_search::plan_lookup`), shared model-aware
/// prompts (`sisu_specs::prompts`), and 1-shot bounded re-plan recovery.
pub struct PlanGenerator {
    config: PlanConfig,
}

impl PlanGenerator {
    pub fn new(config: PlanConfig) -> Self {
        Self { config }
    }

    /// Generate a milestone plan for `workspace_spec.goal`, validate it through
    /// the deterministic plan gate (retrying once with actionable diagnostics if
    /// rejected), and register the milestones in `state.toml`.
    pub async fn generate_and_validate(
        &self,
        project_dir: &Path,
        workspace_spec: &WorkspaceSpec,
        search_filter: &SearchFilter,
        search: &SisuSearchEngine,
        llm: &dyn ExecutionLlm,
        state: &mut WorkspaceState,
    ) -> Result<MilestonePlan> {
        self.generate_and_validate_observed(
            project_dir,
            workspace_spec,
            search_filter,
            search,
            llm,
            state,
            super::RunProgress::default(),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn generate_and_validate_observed(
        &self,
        project_dir: &Path,
        workspace_spec: &WorkspaceSpec,
        search_filter: &SearchFilter,
        search: &SisuSearchEngine,
        llm: &dyn ExecutionLlm,
        state: &mut WorkspaceState,
        progress: super::RunProgress<'_>,
    ) -> Result<MilestonePlan> {
        let profile = ModelPromptProfile::from_workspace_spec(workspace_spec);

        // 1. Multi-clause Plan-mode retrieval: metadata only (`index_id`, `symbol`, `desc`, `helper`, NO `code`).
        let (plan_hits, plan_log_ids) = multi_clause_plan_lookup(
            &workspace_spec.goal,
            search_filter,
            search,
            self.config.plan_top_k,
        )?;
        progress.retrieval(None, None, &plan_log_ids);

        let base_prompt = build_plan_prompt(
            workspace_spec,
            &plan_hits,
            self.config.max_milestones,
        );

        let total_attempts = 1 + self.config.max_replan_retries;
        let mut current_prompt = base_prompt.clone();
        let mut last_error_msg = String::new();

        for attempt in 0..total_attempts {
            progress.check()?;
            let raw_response = match progress
                .complete(llm, &current_prompt, ExecutionPhase::Plan)
                .await
                .context("LLM failed while generating milestone plan")
            {
                Ok(resp) => resp,
                Err(err) if err.is::<super::ExecutionCancelled>() => return Err(err),
                Err(err) => {
                    state.record_phase_failure(
                        None,
                        ExecutionPhase::Plan.as_str(),
                        err.to_string(),
                        None,
                        false,
                    );
                    let _ = save_workspace_state(project_dir, state);
                    return Err(err);
                }
            };

            let milestones = match parse_plan_response(&raw_response) {
                Ok(m) => m,
                Err(err) => {
                    last_error_msg = format!("failed to parse milestone plan JSON: {err}");
                    if attempt + 1 < total_attempts {
                        let guidance =
                            replan_correction_guidance(&profile, std::slice::from_ref(&last_error_msg));
                        current_prompt = format!("{guidance}\n\n{base_prompt}");
                        continue;
                    }
                    state.record_phase_failure(
                        None,
                        ExecutionPhase::Plan.as_str(),
                        &last_error_msg,
                        None,
                        false,
                    );
                    let _ = save_workspace_state(project_dir, state);
                    bail!("{last_error_msg}");
                }
            };

            // 2. Deterministic plan gate BEFORE any file edits or execution begin.
            let violations = validate_plan_with_context(
                Some(project_dir),
                &milestones,
                &workspace_spec.locked_paths,
                search,
                self.config.max_milestones,
            )?;

            if violations.is_empty() {
                // 3. Register validated milestones in `.sisu/state.toml`.
                for m in &milestones {
                    state.upsert_milestone(m.id.clone(), m.title.clone());
                }
                save_workspace_state(project_dir, state)?;

                return Ok(MilestonePlan {
                    goal: workspace_spec.goal.clone(),
                    milestones,
                    retrieved_plan_hits: plan_hits,
                    plan_log_ids,
                    replan_attempts: attempt,
                });
            }

            let violation_strings: Vec<String> =
                violations.iter().map(ToString::to_string).collect();
            last_error_msg = format!(
                "plan gate rejected milestone plan: {}",
                violation_strings.join("; ")
            );

            if attempt + 1 < total_attempts {
                let guidance = replan_correction_guidance(&profile, &violation_strings);
                current_prompt = format!("{guidance}\n\n{base_prompt}");
                continue;
            }
        }

        state.record_phase_failure(
            None,
            ExecutionPhase::Plan.as_str(),
            &last_error_msg,
            None,
            false,
        );
        let _ = save_workspace_state(project_dir, state);
        bail!("{last_error_msg}")
    }
}

/// Extract distinct substantive requirement clauses from a multi-part goal
/// (numbered `(1)`, `(2)`, `(3)`, `1)`, `2)`, bullet lines, or multi-sentence
/// goals) while stripping negative file-lock instructions (`Do not modify ...`).
pub fn extract_goal_clauses(goal: &str) -> Vec<String> {
    let trimmed = goal.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    // 1. Check for inline numbered markers like `(1) ... (2) ... (3) ...`.
    let mut marker_starts: Vec<usize> = Vec::new();
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'(' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1 && j < bytes.len() && bytes[j] == b')' {
                let before_ok = i == 0 || bytes[i - 1].is_ascii_whitespace() || bytes[i - 1] == b':';
                if before_ok {
                    marker_starts.push(i);
                    i = j + 1;
                    continue;
                }
            }
        }
        i += 1;
    }

    let raw_clauses: Vec<String> = if marker_starts.len() >= 2 {
        let mut out = Vec::new();
        for (idx, &start) in marker_starts.iter().enumerate() {
            let end = marker_starts.get(idx + 1).copied().unwrap_or(trimmed.len());
            let slice = trimmed[start..end].trim();
            // Strip leading `(N)` marker cleanly.
            let body = slice
                .find(')')
                .map(|p| slice[p + 1..].trim())
                .unwrap_or(slice);
            if !body.is_empty() {
                out.push(strip_negative_lock_sentences(body));
            }
        }
        out
    } else {
        // 2. Check multi-line bullet/numbered lists.
        let lines: Vec<&str> = trimmed
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if lines.len() >= 2 {
            lines
                .into_iter()
                .map(strip_bullet_or_number_prefix)
                .map(strip_negative_lock_sentences)
                .collect()
        } else {
            // 3. Fall back to distinct sentences separated by `. ` or `; `.
            split_sentences(trimmed)
                .into_iter()
                .map(|s| strip_negative_lock_sentences(&s))
                .collect()
        }
    };

    raw_clauses
        .into_iter()
        .map(|c| c.trim().to_owned())
        .filter(|c| c.len() >= 18 && !is_negative_lock_instruction(c))
        .take(6)
        .collect()
}

fn strip_bullet_or_number_prefix(line: &str) -> &str {
    let s = line.trim_start();
    if let Some(rest) = s
        .strip_prefix("- ")
        .or_else(|| s.strip_prefix("* "))
        .or_else(|| s.strip_prefix("• "))
    {
        return rest.trim();
    }
    let bytes = s.as_bytes();
    let mut digits = 0;
    while digits < bytes.len() && bytes[digits].is_ascii_digit() {
        digits += 1;
    }
    if digits > 0 && digits < bytes.len() && matches!(bytes[digits], b'.' | b')') {
        return s[digits + 1..].trim();
    }
    s
}

fn split_sentences(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 0;
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if (bytes[i] == b'.' || bytes[i] == b';') && bytes[i + 1].is_ascii_whitespace() {
            // Avoid splitting version numbers (`v2.14`) or file names (`src/foo.py`).
            let prev_is_digit = i > 0 && bytes[i - 1].is_ascii_digit();
            let next_after_space = text[i + 1..].trim_start().as_bytes().first().copied();
            let looks_like_sentence_end =
                bytes[i] == b';' || (!prev_is_digit && next_after_space.is_some_and(|b| b.is_ascii_uppercase() || b == b'('));
            if looks_like_sentence_end {
                let seg = text[start..=i].trim();
                if !seg.is_empty() {
                    out.push(seg.to_owned());
                }
                start = i + 1;
            }
        }
        i += 1;
    }
    let tail = text[start..].trim();
    if !tail.is_empty() {
        out.push(tail.to_owned());
    }
    out
}

fn is_negative_lock_instruction(clause: &str) -> bool {
    let lower = clause.trim().to_ascii_lowercase();
    lower.starts_with("do not modify")
        || lower.starts_with("don't modify")
        || lower.starts_with("never modify")
        || lower.starts_with("do not edit")
        || lower.starts_with("never edit")
        || lower.starts_with("do not touch")
}

fn strip_negative_lock_sentences(text: &str) -> String {
    let parts = split_sentences(text);
    if parts.len() <= 1 {
        return text.trim().to_owned();
    }
    parts
        .into_iter()
        .filter(|s| !is_negative_lock_instruction(s))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Perform coverage-preserving Plan-mode lookup across both the full goal and
/// individual goal clauses so secondary requirements are never crowded out of
/// `top_k` results.
pub fn multi_clause_plan_lookup(
    goal: &str,
    search_filter: &SearchFilter,
    search: &SisuSearchEngine,
    top_k: usize,
) -> Result<(Vec<PlanHit>, Vec<i64>)> {
    let mut log_ids = Vec::new();
    let full_res = search.plan_lookup(goal, search_filter, top_k)?;
    log_ids.push(full_res.log_id);

    let clauses = extract_goal_clauses(goal);
    if clauses.len() < 2 || top_k == 0 {
        return Ok((full_res.hits, log_ids));
    }

    let mut per_clause_hits: Vec<Vec<PlanHit>> = Vec::with_capacity(clauses.len());
    for clause in &clauses {
        let res = search.plan_lookup(clause, search_filter, 3)?;
        log_ids.push(res.log_id);
        per_clause_hits.push(res.hits);
    }

    // Track best observed score per index_id across full-goal + clause queries.
    let mut best_by_id: BTreeMap<String, PlanHit> = BTreeMap::new();
    for hit in full_res
        .hits
        .iter()
        .chain(per_clause_hits.iter().flat_map(|v| v.iter()))
    {
        best_by_id
            .entry(hit.index_id.clone())
            .and_modify(|existing| {
                if hit.score > existing.score {
                    *existing = hit.clone();
                }
            })
            .or_insert_with(|| hit.clone());
    }

    let mut selected: Vec<PlanHit> = Vec::with_capacity(top_k);
    let mut seen: HashSet<String> = HashSet::new();

    // Pass 1 (Coverage guarantee): select the top unique hit from each clause first.
    for clause_hits in &per_clause_hits {
        if selected.len() >= top_k {
            break;
        }
        if let Some(hit) = clause_hits.iter().find(|h| !seen.contains(&h.index_id)) {
            seen.insert(hit.index_id.clone());
            selected.push(
                best_by_id
                    .get(&hit.index_id)
                    .cloned()
                    .unwrap_or_else(|| hit.clone()),
            );
        }
    }

    // Pass 2: fill remaining slots from full-goal hits in rank order.
    for hit in &full_res.hits {
        if selected.len() >= top_k {
            break;
        }
        if seen.insert(hit.index_id.clone()) {
            selected.push(
                best_by_id
                    .get(&hit.index_id)
                    .cloned()
                    .unwrap_or_else(|| hit.clone()),
            );
        }
    }

    // Pass 3: fill any leftover slots with highest-scoring remaining clause hits.
    if selected.len() < top_k {
        let mut leftovers: Vec<PlanHit> = best_by_id
            .into_values()
            .filter(|h| !seen.contains(&h.index_id))
            .collect();
        leftovers.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.index_id.cmp(&b.index_id))
        });
        for hit in leftovers {
            if selected.len() >= top_k {
                break;
            }
            if seen.insert(hit.index_id.clone()) {
                selected.push(hit);
            }
        }
    }

    Ok((selected, log_ids))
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
    validate_plan_with_context(None, milestones, locked_paths, search, max_milestones)
}

/// Workspace-aware deterministic plan gate that also inspects existing
/// `target_files` on disk via Tree-sitter to reject plans listing imported
/// external symbols in `expected_symbols`.
pub fn validate_plan_with_context(
    project_dir: Option<&Path>,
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
        if m.expected_symbols.iter().all(|s| s.trim().is_empty()) {
            violations.push(PlanGateViolation::EmptyExpectedSymbols {
                milestone_id: id.to_owned(),
            });
        }

        let mut valid_rel_targets = Vec::new();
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
                    } else {
                        valid_rel_targets.push(rel);
                    }
                }
            }
        }

        // Check existing target files on disk so imported external symbols are caught
        // deterministically before Build runs.
        if let Some(proj) = project_dir {
            let mut imported_by_file: Vec<(String, HashSet<String>, Vec<String>)> = Vec::new();
            for rel in &valid_rel_targets {
                let full = proj.join(rel);
                if !full.is_file() {
                    continue;
                }
                let Ok(src) = std::fs::read_to_string(&full) else {
                    continue;
                };
                let imports: HashSet<String> = inspect_imported_symbols(&full, &src)
                    .unwrap_or_default()
                    .into_iter()
                    .collect();
                let locals: Vec<String> = inspect_file_symbols(&full, &src)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|s| s.name)
                    .collect();
                if !imports.is_empty() {
                    imported_by_file.push((rel.clone(), imports, locals));
                }
            }

            if !imported_by_file.is_empty() {
                for expected in &m.expected_symbols {
                    let sym = expected.trim();
                    if sym.is_empty() {
                        continue;
                    }
                    let is_declared_anywhere = imported_by_file
                        .iter()
                        .any(|(_, _, locals)| locals.iter().any(|l| l == sym));
                    if is_declared_anywhere {
                        continue;
                    }
                    if let Some((file, _, locals)) = imported_by_file
                        .iter()
                        .find(|(_, imports, _)| imports.contains(sym))
                    {
                        violations.push(PlanGateViolation::ImportedExpectedSymbol {
                            milestone_id: id.to_owned(),
                            symbol: sym.to_owned(),
                            file: file.clone(),
                            local_declarations: locals.clone(),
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

/// Build the compact Plan-mode prompt composed from shared `sisu_specs::prompts`
/// guidance and Plan-mode metadata hits (no full `code`).
pub fn build_plan_prompt(
    workspace_spec: &WorkspaceSpec,
    plan_hits: &[PlanHit],
    max_milestones: usize,
) -> String {
    let profile = ModelPromptProfile::from_workspace_spec(workspace_spec);
    let guidance = plan_phase_guidance(&profile, max_milestones);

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
{guidance}

Goal: {goal}
Language: {lang}
Framework: {framework_line}
Verification commands: {verify}
Locked paths (FORBIDDEN in target_files): {locked}

Shard metadata (Plan mode — reference ONLY listed index_ids):
{catalog}
Required JSON schema:
{{
  \"milestones\": [
    {{
      \"id\": \"m1\",
      \"title\": \"Short milestone title\",
      \"description\": \"Concrete implementation scope\",
      \"target_files\": [\"src/module.ext\"],
      \"expected_symbols\": [\"LocallyDeclaredSymbol\"],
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
    let mut payload: RawPlanPayload = serde_json::from_str(json_str).map_err(|err| {
        anyhow::anyhow!(
            "failed to deserialize milestone plan JSON from LLM response: {err} ({})",
            format_raw_response_preview(raw)
        )
    })?;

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
