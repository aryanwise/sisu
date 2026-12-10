use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::sisu_execution::ast::check_syntax;
use crate::sisu_execution::checker::{CheckReport, MilestoneChecker};
use crate::sisu_execution::plan::PlannedMilestone;
use crate::sisu_execution::{
    ExecutionLlm, RigLlmClient, apply_edits_safely, extract_json_block, parse_edit_batch_response,
};
use crate::sisu_search::SisuSearchEngine;
use crate::sisu_specs::language_config::LanguageConfig;
use crate::sisu_specs::models_config::ModelConfig;
use crate::sisu_specs::shadow_git::ShadowGit;
use crate::sisu_specs::sisu_home::SisuHome;
use crate::sisu_specs::workspace_state::{WorkspaceSpec, WorkspaceState};

/// Base system prompt used when constructing a dedicated judge `rig::Agent` or
/// framing judge prompts when reusing the primary agent.
pub const BASE_JUDGE_SYSTEM_PROMPT: &str = "\
You are sisu's post-verification code judge.
The deterministic checker and tests already passed, so focus strictly on semantic alignment with the user's goal:
- Catch hardcoded test outputs, brittle shortcuts, stubbed edge cases, or ignored requirements.
- Approve cleanly when the implementation genuinely satisfies the milestone intent.
- Respond ONLY with strict JSON.";

/// Optional configuration for post-checker semantic judging.
#[derive(Debug, Clone, Default)]
pub struct JudgeConfig {
    /// Judge runs ONLY when `enabled == true` and ONLY after `checker/` passes.
    pub enabled: bool,
    /// Optional separate model configuration for the judge (if `None`, reuses primary LLM).
    pub separate_model: Option<ModelConfig>,
    /// Optional user-defined judge criteria appended to [`BASE_JUDGE_SYSTEM_PROMPT`].
    pub user_prompt: Option<String>,
    /// Maximum diff bytes included in the judge review prompt.
    pub max_diff_bytes: usize,
    /// Restrict any bounded revision edits strictly to `milestone.target_files`.
    pub enforce_target_files: bool,
}

impl JudgeConfig {
    pub fn disabled() -> Self {
        Self::default()
    }

    pub fn enabled_reusing_primary(user_prompt: Option<String>) -> Self {
        Self {
            enabled: true,
            separate_model: None,
            user_prompt,
            max_diff_bytes: 8_000,
            enforce_target_files: true,
        }
    }

    pub fn enabled_with_model(model: ModelConfig, user_prompt: Option<String>) -> Self {
        Self {
            enabled: true,
            separate_model: Some(model),
            user_prompt,
            max_diff_bytes: 8_000,
            enforce_target_files: true,
        }
    }

    /// Compose the judge system prompt from [`BASE_JUDGE_SYSTEM_PROMPT`] and optional user criteria.
    pub fn build_system_prompt(&self) -> String {
        match self.user_prompt.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(extra) => format!("{BASE_JUDGE_SYSTEM_PROMPT}\n\nAdditional user judge instructions:\n{extra}"),
            None => BASE_JUDGE_SYSTEM_PROMPT.to_owned(),
        }
    }

    /// Instantiate a dedicated [`RigLlmClient`] if `separate_model` is configured.
    pub fn build_separate_client(&self, home: &SisuHome) -> Result<Option<RigLlmClient>> {
        let Some(model) = &self.separate_model else {
            return Ok(None);
        };
        let sys = self.build_system_prompt();
        let agent = model.build_agent_with_home(&sys, home)?;
        Ok(Some(RigLlmClient::new(agent)))
    }
}

/// Structured JSON verdict returned by the judge LLM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JudgeVerdict {
    pub approved: bool,
    #[serde(default)]
    pub issues: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_revision: Option<String>,
}

/// Complete outcome of running [`MilestoneJudge::review_and_optionally_revise`].
#[derive(Debug, Clone)]
pub struct JudgeOutcome {
    pub initial_verdict: JudgeVerdict,
    pub final_verdict: JudgeVerdict,
    pub revision_attempted: bool,
    pub revision_passed_checker: bool,
    pub rolled_back_failed_revision: bool,
    pub revised_check: Option<CheckReport>,
}

/// Post-checker LLM judge that inspects milestone diffs for intent alignment
/// and hardcoding/shortcuts, allowing at most **1 bounded revision pass**.
pub struct MilestoneJudge {
    config: JudgeConfig,
}

impl MilestoneJudge {
    pub fn new(config: JudgeConfig) -> Self {
        Self { config }
    }

    /// Inspect a milestone that already passed `checker/`.
    ///
    /// - Uses `judge_llm` (either a dedicated model client or the primary LLM).
    /// - If rejected, asks `builder_llm` for at most **1 bounded revision**,
    ///   re-validates syntax + permitted paths + `MilestoneChecker`, and rolls
    ///   back to `passing_snapshot` if the revision breaks any check.
    #[allow(clippy::too_many_arguments)]
    pub async fn review_and_optionally_revise(
        &self,
        project_dir: &Path,
        workspace_spec: &WorkspaceSpec,
        language: &LanguageConfig,
        milestone: &PlannedMilestone,
        base_checkpoint: &str,
        passing_snapshot: &str,
        shadow_git: &ShadowGit,
        checker: &MilestoneChecker,
        search: &SisuSearchEngine,
        builder_llm: &dyn ExecutionLlm,
        judge_llm: &dyn ExecutionLlm,
        state: &mut WorkspaceState,
    ) -> Result<JudgeOutcome> {
        let max_bytes = if self.config.max_diff_bytes == 0 {
            8_000
        } else {
            self.config.max_diff_bytes
        };
        let diff_patch = shadow_git.diff_patch_from(base_checkpoint, max_bytes)?;
        let target_contents = read_target_files_for_review(project_dir, &milestone.target_files);

        // 1. Initial judge review.
        let judge_prompt = build_judge_prompt(
            &self.config,
            workspace_spec,
            milestone,
            &diff_patch,
            &target_contents,
        );
        let raw_verdict = judge_llm
            .complete(&judge_prompt)
            .await
            .context("judge LLM failed while reviewing milestone")?;
        let initial_verdict = parse_judge_verdict(&raw_verdict)?;

        if initial_verdict.approved {
            return Ok(JudgeOutcome {
                final_verdict: initial_verdict.clone(),
                initial_verdict,
                revision_attempted: false,
                revision_passed_checker: false,
                rolled_back_failed_revision: false,
                revised_check: None,
            });
        }

        // 2. Bounded revision pass (strictly at most 1 attempt).
        let revision_prompt = build_revision_prompt(
            workspace_spec,
            milestone,
            &initial_verdict,
            &target_contents,
        );
        let raw_revision = builder_llm
            .complete(&revision_prompt)
            .await
            .context("builder LLM failed during bounded judge revision")?;

        let edits = match parse_edit_batch_response(&raw_revision) {
            Ok(e) if !e.is_empty() => e,
            _ => {
                return Ok(JudgeOutcome {
                    final_verdict: initial_verdict.clone(),
                    initial_verdict,
                    revision_attempted: true,
                    revision_passed_checker: false,
                    rolled_back_failed_revision: false,
                    revised_check: None,
                });
            }
        };

        // Pre-check revision syntax before touching the already-passing workspace.
        let has_syntax_err = edits
            .iter()
            .any(|e| check_syntax(Path::new(&e.path), &e.content).has_error);
        if has_syntax_err {
            return Ok(JudgeOutcome {
                final_verdict: initial_verdict.clone(),
                initial_verdict,
                revision_attempted: true,
                revision_passed_checker: false,
                rolled_back_failed_revision: false,
                revised_check: None,
            });
        }

        let allowed_targets = if self.config.enforce_target_files {
            Some(milestone.target_files.as_slice())
        } else {
            None
        };
        if apply_edits_safely(
            project_dir,
            &edits,
            &workspace_spec.locked_paths,
            allowed_targets,
        )
        .is_err()
        {
            return Ok(JudgeOutcome {
                final_verdict: initial_verdict.clone(),
                initial_verdict,
                revision_attempted: true,
                revision_passed_checker: false,
                rolled_back_failed_revision: false,
                revised_check: None,
            });
        }

        // Re-run deterministic checker against the pre-milestone base checkpoint
        // using a speculative state clone so a failed judge revision never mutates
        // the already-completed milestone status in `.sisu/state.toml`.
        let mut speculative_state = state.clone();
        let revised_check = checker.verify_milestone(
            project_dir,
            workspace_spec,
            language,
            milestone,
            base_checkpoint,
            shadow_git,
            search,
            &[],
            &mut speculative_state,
            true,
        )?;

        if !revised_check.passed {
            // Revision broke deterministic checks -> restore the verified passing snapshot and state.
            let _ = shadow_git.rollback(passing_snapshot)?;
            let _ = crate::sisu_specs::workspace_state::save_workspace_state(project_dir, state);
            return Ok(JudgeOutcome {
                final_verdict: initial_verdict.clone(),
                initial_verdict,
                revision_attempted: true,
                revision_passed_checker: false,
                rolled_back_failed_revision: true,
                revised_check: Some(revised_check),
            });
        }
        *state = speculative_state;

        // Re-judge once after verified revision (no further revisions allowed).
        let updated_diff = shadow_git.diff_patch_from(base_checkpoint, max_bytes)?;
        let updated_targets = read_target_files_for_review(project_dir, &milestone.target_files);
        let followup_prompt = build_judge_prompt(
            &self.config,
            workspace_spec,
            milestone,
            &updated_diff,
            &updated_targets,
        );
        let final_verdict = match judge_llm.complete(&followup_prompt).await {
            Ok(raw) => parse_judge_verdict(&raw).unwrap_or_else(|_| initial_verdict.clone()),
            Err(_) => initial_verdict.clone(),
        };

        Ok(JudgeOutcome {
            initial_verdict,
            final_verdict,
            revision_attempted: true,
            revision_passed_checker: true,
            rolled_back_failed_revision: false,
            revised_check: Some(revised_check),
        })
    }
}

fn read_target_files_for_review(
    project_dir: &Path,
    target_files: &[String],
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for rel in target_files {
        if let Ok(content) = std::fs::read_to_string(project_dir.join(rel)) {
            out.push((rel.clone(), content));
        }
    }
    out
}

fn build_judge_prompt(
    config: &JudgeConfig,
    workspace_spec: &WorkspaceSpec,
    milestone: &PlannedMilestone,
    diff_patch: &str,
    target_contents: &[(String, String)],
) -> String {
    let mut files_block = String::new();
    for (path, content) in target_contents {
        files_block.push_str(&format!("--- {path} ---\n{content}\n"));
    }

    format!(
        "\
{sys_prompt}

Project goal: {goal}
Milestone `{id}`: {title}
Milestone description: {desc}
Expected symbols: {symbols}

Diff relative to prior checkpoint:
```diff
{diff_patch}
```

Current target files:
{files_block}
Evaluate whether this implementation genuinely fulfills the milestone without hardcoding, test-gaming, or shortcuts.
Return ONLY valid JSON:
{{
  \"approved\": true,
  \"issues\": [],
  \"suggested_revision\": null
}}",
        sys_prompt = config.build_system_prompt(),
        goal = workspace_spec.goal,
        id = milestone.id,
        title = milestone.title,
        desc = milestone.description,
        symbols = milestone.expected_symbols.join(", "),
    )
}

fn build_revision_prompt(
    workspace_spec: &WorkspaceSpec,
    milestone: &PlannedMilestone,
    verdict: &JudgeVerdict,
    target_contents: &[(String, String)],
) -> String {
    let mut files_block = String::new();
    for (path, content) in target_contents {
        files_block.push_str(&format!("--- {path} ---\n{content}\n"));
    }
    let issues_list = verdict
        .issues
        .iter()
        .map(|i| format!("  - {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let suggestion = verdict
        .suggested_revision
        .as_deref()
        .unwrap_or("Fix the reported issues cleanly without breaking tests.");

    format!(
        "\
Perform a single bounded revision for milestone `{id}` ({title}) to resolve judge feedback.
Goal: {goal}
Permitted target_files: {targets}
Required non-stub expected_symbols: {symbols}
Locked paths (FORBIDDEN): {locked}

Judge issues:
{issues_list}

Suggested revision: {suggestion}

Current target files:
{files_block}
Return ONLY valid JSON matching:
{{
  \"edits\": [
    {{
      \"path\": \"relative/path.ext\",
      \"content\": \"revised file contents\"
    }}
  ]
}}",
        id = milestone.id,
        title = milestone.title,
        goal = workspace_spec.goal,
        targets = milestone.target_files.join(", "),
        symbols = milestone.expected_symbols.join(", "),
        locked = workspace_spec.locked_paths.join(", "),
    )
}

pub fn parse_judge_verdict(raw: &str) -> Result<JudgeVerdict> {
    let json_str = extract_json_block(raw)?;
    serde_json::from_str(json_str)
        .context("failed to deserialize judge verdict JSON from LLM response")
}
