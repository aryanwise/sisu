use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::sisu_execution::ast::summarize_workspace_symbols;
use crate::sisu_execution::plan::PlannedMilestone;
use crate::sisu_execution::{
    ExecutionLlm, ExecutionPhase, FileEdit, RunProgress, apply_edits_safely,
    normalize_rel_path, parse_edit_batch_response,
};
use crate::sisu_search::{BuildSnippet, SisuSearchEngine};
use crate::sisu_specs::prompts::{ModelPromptProfile, build_phase_guidance};
use crate::sisu_specs::workspace_state::{WorkspaceSpec, WorkspaceState};

/// Verified on-disk workspace state forwarded into subsequent milestones rather
/// than relying on unverified model self-claims.
#[derive(Debug, Clone, Default)]
pub struct VerifiedWorkspaceContext {
    /// Files verified on disk from prior completed milestones.
    pub verified_files: Vec<String>,
    /// Tree-sitter AST summary of verified on-disk symbols and signatures.
    pub verified_symbols_summary: String,
    /// Rolling completed step summaries read from `.sisu/state.toml`.
    pub completed_steps: Vec<String>,
}

impl VerifiedWorkspaceContext {
    /// Inspect real files on disk via Tree-sitter to build a grounded context
    /// snapshot for the next milestone.
    pub fn from_disk(
        project_dir: &Path,
        tracked_files: &[String],
        state: &WorkspaceState,
    ) -> Self {
        let mut unique = BTreeSet::new();
        for f in tracked_files {
            if let Ok(norm) = normalize_rel_path(f) {
                if project_dir.join(&norm).is_file() {
                    unique.insert(norm);
                }
            }
        }
        let verified_files: Vec<String> = unique.into_iter().collect();
        let verified_symbols_summary = summarize_workspace_symbols(project_dir, &verified_files);

        Self {
            verified_files,
            verified_symbols_summary,
            completed_steps: state.completed_steps.clone(),
        }
    }
}

/// Output produced by [`BuildExecutor::execute_milestone`].
#[derive(Debug, Clone)]
pub struct BuildOutcome {
    pub milestone_id: String,
    pub edits: Vec<FileEdit>,
    pub applied_files: Vec<String>,
    pub fetched_snippets: Vec<BuildSnippet>,
    pub build_log_ids: Vec<i64>,
}

/// Executes an active milestone by hydrating its `shard_index_ids` via
/// `sisu_search::build_fetch` (full `code` + up to two 1-hop `related_ids`),
/// prompting the `rig` agent with verified on-disk context, and applying edits
/// strictly within permitted non-locked paths.
#[derive(Debug, Clone)]
pub struct BuildExecutor {
    /// When `true` (default), edits are restricted strictly to `milestone.target_files`
    /// (in addition to blocking `locked_paths`).
    pub enforce_target_files: bool,
}

impl Default for BuildExecutor {
    fn default() -> Self {
        Self {
            enforce_target_files: true,
        }
    }
}

impl BuildExecutor {
    pub fn new(enforce_target_files: bool) -> Self {
        Self {
            enforce_target_files,
        }
    }

    pub async fn execute_milestone(
        &self,
        project_dir: &Path,
        workspace_spec: &WorkspaceSpec,
        milestone: &PlannedMilestone,
        verified_ctx: &VerifiedWorkspaceContext,
        search: &SisuSearchEngine,
        llm: &dyn ExecutionLlm,
    ) -> Result<BuildOutcome> {
        self.execute_milestone_observed(
            project_dir,
            workspace_spec,
            milestone,
            verified_ctx,
            search,
            llm,
            RunProgress::default(),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn execute_milestone_observed(
        &self,
        project_dir: &Path,
        workspace_spec: &WorkspaceSpec,
        milestone: &PlannedMilestone,
        verified_ctx: &VerifiedWorkspaceContext,
        search: &SisuSearchEngine,
        llm: &dyn ExecutionLlm,
        progress: RunProgress<'_>,
    ) -> Result<BuildOutcome> {
        progress.check()?;
        // 1. Hydrate full code snippets + up to two 1-hop `related_ids` prerequisites
        //    via O(1) SQLite `build_fetch` (which also logs into `rerank_logs`).
        let mut fetched_snippets = Vec::new();
        let mut build_log_ids = Vec::new();
        for index_id in &milestone.shard_index_ids {
            if let Some(fetched) = search.build_fetch(index_id)? {
                build_log_ids.push(fetched.log_id);
                fetched_snippets.push(fetched.snippet);
            }
        }
        progress.retrieval(Some(&milestone.id), None, &build_log_ids);
        progress.check()?;

        // 2. Read existing on-disk contents of `milestone.target_files` so edits are grounded.
        let existing_targets = read_existing_target_files(project_dir, &milestone.target_files);

        // 3. Build compact, grounded Build prompt and invoke the LLM.
        let prompt = build_milestone_prompt(
            workspace_spec,
            milestone,
            verified_ctx,
            &existing_targets,
            &fetched_snippets,
        );
        let raw_response = progress
            .complete(llm, &prompt, ExecutionPhase::Build)
            .await
            .with_context(|| format!("LLM failed during build of milestone '{}'", milestone.id))?;

        let edits = parse_edit_batch_response(&raw_response)?;
        if edits.is_empty() {
            bail!(
                "LLM returned zero file edits for milestone '{}'",
                milestone.id
            );
        }

        // 4. Enforce permitted paths (`locked_paths` always blocked; target_files enforced if enabled).
        let allowed_targets = if self.enforce_target_files {
            Some(milestone.target_files.as_slice())
        } else {
            None
        };
        progress.check()?;
        let applied_files = apply_edits_safely(
            project_dir,
            &edits,
            &workspace_spec.locked_paths,
            allowed_targets,
        )?;

        Ok(BuildOutcome {
            milestone_id: milestone.id.clone(),
            edits,
            applied_files,
            fetched_snippets,
            build_log_ids,
        })
    }
}

fn read_existing_target_files(
    project_dir: &Path,
    target_files: &[String],
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for rel in target_files {
        if let Ok(norm) = normalize_rel_path(rel) {
            if let Ok(content) = std::fs::read_to_string(project_dir.join(&norm)) {
                out.push((norm, content));
            }
        }
    }
    out
}

/// Compose the Build-mode prompt from shared `sisu_specs::prompts` guidance,
/// verified on-disk workspace symbols, hydrated `build_fetch` snippets (including
/// deduplicated 1-hop prerequisites), and the delimited raw file-block contract.
pub fn build_milestone_prompt(
    workspace_spec: &WorkspaceSpec,
    milestone: &PlannedMilestone,
    verified_ctx: &VerifiedWorkspaceContext,
    existing_targets: &[(String, String)],
    fetched_snippets: &[BuildSnippet],
) -> String {
    let profile = ModelPromptProfile::from_workspace_spec(workspace_spec);
    let guidance = build_phase_guidance(&profile);

    let mut snippet_section = String::new();
    if fetched_snippets.is_empty() {
        snippet_section.push_str("  (no shard snippets fetched)\n");
    } else {
        let mut rendered_ids = BTreeSet::new();
        for item in fetched_snippets {
            if rendered_ids.insert(item.primary.index_id.clone()) {
                snippet_section.push_str(&format!(
                    "### Primary [{}] `{}` ({})\nDescription: {}\nHelper: {}\nError tags: {}\n```\n{}\n```\n",
                    item.primary.index_id,
                    item.primary.symbol,
                    item.primary.kind,
                    item.primary.description,
                    item.primary.helper,
                    item.primary.error_tags.join(", "),
                    item.primary.code
                ));
            }
            for prereq in &item.prerequisites {
                if rendered_ids.insert(prereq.index_id.clone()) {
                    snippet_section.push_str(&format!(
                        "#### Prerequisite [{}] `{}`\nDescription: {}\n```\n{}\n```\n",
                        prereq.index_id, prereq.symbol, prereq.description, prereq.code
                    ));
                }
            }
        }
    }

    let mut targets_section = String::new();
    if existing_targets.is_empty() {
        targets_section.push_str("  (target files do not exist yet — create them)\n");
    } else {
        for (path, content) in existing_targets {
            targets_section.push_str(&format!("--- {path} ---\n{content}\n"));
        }
    }

    let completed_block = if verified_ctx.completed_steps.is_empty() {
        "  (none yet)".to_owned()
    } else {
        verified_ctx
            .completed_steps
            .iter()
            .map(|s| format!("  - {s}"))
            .collect::<Vec<_>>()
            .join("\n")
    };

    format!(
        "\
{guidance}

Milestone `{id}`: {title}
Goal: {goal}
Language: {lang}
Milestone details: {desc}
Permitted target_files: {targets}
Required local non-stub expected_symbols: {symbols}
Locked paths (FORBIDDEN): {locked}

Previously completed milestones (verified):
{completed_block}

Verified on-disk workspace symbols:
{verified_syms}

Current target file contents on disk:
{targets_section}
Hydrated shard reference snippets (primary + 1-hop prerequisites):
{snippet_section}
Required output format (raw code, no JSON escaping):
<<<FILE: relative/path.ext>>>
<complete file contents>
<<<END_FILE>>>",
        id = milestone.id,
        title = milestone.title,
        goal = workspace_spec.goal,
        lang = workspace_spec.language,
        desc = milestone.description,
        targets = milestone.target_files.join(", "),
        symbols = milestone.expected_symbols.join(", "),
        locked = workspace_spec.locked_paths.join(", "),
        verified_syms = verified_ctx.verified_symbols_summary,
    )
}
