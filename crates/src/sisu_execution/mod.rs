pub mod ast;
pub mod build;
pub mod checker;
pub mod judge;
pub mod plan;
pub mod repair;

use std::future::Future;
use std::path::{Component, Path};
use std::pin::Pin;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::sisu_execution::build::{BuildExecutor, BuildOutcome, VerifiedWorkspaceContext};
use crate::sisu_execution::checker::{CheckReport, MilestoneChecker};
use crate::sisu_execution::judge::{JudgeConfig, JudgeOutcome, MilestoneJudge};
use crate::sisu_execution::plan::{MilestonePlan, PlanConfig, PlanGenerator, PlannedMilestone};
use crate::sisu_execution::repair::{RepairConfig, RepairLoop, RepairOutcome};
use crate::sisu_search::{SearchFilter, SisuSearchEngine};
use crate::sisu_specs::language_config::LanguageConfig;
use crate::sisu_specs::models_config::ModelConfig;
use crate::sisu_specs::shadow_git::ShadowGit;
use crate::sisu_specs::shards::{list_unpacked_shards, normalize_shard_id};
use crate::sisu_specs::sisu_home::SisuHome;
use crate::sisu_specs::workspace_state::{
    WorkspaceSpec, WorkspaceState, load_workspace_spec, load_workspace_state, save_workspace_state,
};
use crate::sisu_specs::SisuSpec;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Model-agnostic completion interface implemented by [`RigLlmClient`] (wrapping
/// `rig::Agent`) and deterministic scripted clients in tests.
pub trait ExecutionLlm: Send + Sync {
    fn complete<'a>(&'a self, prompt: &'a str) -> BoxFuture<'a, Result<String>>;
}

/// Concrete [`ExecutionLlm`] adapter backed by a configured `rig::Agent`.
pub struct RigLlmClient {
    agent: rig::Agent,
}

impl RigLlmClient {
    pub fn new(agent: rig::Agent) -> Self {
        Self { agent }
    }

    pub fn from_spec(spec: &SisuSpec, home: &SisuHome) -> Result<Self> {
        Ok(Self::new(spec.build_agent_with_home(home)?))
    }

    pub fn from_model_config(
        model: &ModelConfig,
        system_prompt: &str,
        home: &SisuHome,
    ) -> Result<Self> {
        Ok(Self::new(model.build_agent_with_home(system_prompt, home)?))
    }
}

impl ExecutionLlm for RigLlmClient {
    fn complete<'a>(&'a self, prompt: &'a str) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            let response = self
                .agent
                .prompt(prompt)
                .await
                .map_err(|err| anyhow::anyhow!("rig agent completion failed: {err}"))?;
            Ok(response.output().to_owned())
        })
    }
}

/// A single full-file edit returned by the LLM in Build, Repair, or Judge Revision stages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEdit {
    pub path: String,
    pub content: String,
}

#[derive(Debug, Deserialize)]
struct EditBatchPayload {
    edits: Vec<FileEdit>,
}

/// Extract a JSON object/array from raw LLM output (supports raw JSON or fenced
/// ```` ```json ... ``` ```` markdown blocks commonly emitted by small local models).
pub fn extract_json_block(raw: &str) -> Result<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("LLM returned empty response where JSON was expected");
    }

    // Prefer fenced markdown code blocks when present.
    if let Some(fence_start) = trimmed.find("```") {
        let after_ticks = &trimmed[fence_start + 3..];
        let after_lang = match after_ticks.find('\n') {
            Some(nl) => &after_ticks[nl + 1..],
            None => after_ticks,
        };
        if let Some(fence_end) = after_lang.find("```") {
            let inside = after_lang[..fence_end].trim();
            if !inside.is_empty() {
                return Ok(inside);
            }
        }
    }

    // Fallback: slice from outermost `{ ... }`.
    if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}')) {
        if start <= end {
            return Ok(&trimmed[start..=end]);
        }
    }

    bail!("could not locate JSON object in LLM response")
}

/// Deserialize a `{"edits": [{"path": "...", "content": "..."}]}` JSON response.
pub fn parse_edit_batch_response(raw: &str) -> Result<Vec<FileEdit>> {
    let json_str = extract_json_block(raw)?;
    let payload: EditBatchPayload = serde_json::from_str(json_str)
        .context("failed to deserialize file edit batch JSON from LLM response")?;
    Ok(payload.edits)
}

/// Validate and normalize a workspace-relative POSIX file path, rejecting
/// absolute paths, empty paths, backslashes, NUL bytes, and `..` traversals.
pub fn normalize_rel_path(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("file path cannot be empty");
    }
    if trimmed.contains('\0') || trimmed.contains('\\') {
        bail!("invalid characters in path '{trimmed}'");
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        bail!("absolute path is forbidden: '{trimmed}'");
    }

    let mut parts = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => {
                let s = seg
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("non-UTF-8 path segment in '{trimmed}'"))?;
                parts.push(s);
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("path traversal or root prefix is forbidden: '{trimmed}'");
            }
        }
    }

    if parts.is_empty() {
        bail!("path resolves to workspace root: '{trimmed}'");
    }
    Ok(parts.join("/"))
}

/// Returns `true` if `rel_path` falls under `.git/` or any configured `locked_paths`
/// entry (e.g. `tests/`, `.sisu/`).
pub fn is_path_locked(rel_path: &str, locked_paths: &[String]) -> bool {
    let norm = rel_path.trim().trim_start_matches("./");
    if norm == ".git" || norm.starts_with(".git/") {
        return true;
    }

    for locked in locked_paths {
        let clean = locked.trim().trim_start_matches("./").trim_end_matches('/');
        if clean.is_empty() {
            continue;
        }
        if norm == clean || norm.starts_with(&format!("{clean}/")) {
            return true;
        }
    }
    false
}

/// Validate and write `edits` strictly within `project_dir`, rejecting any path
/// that escapes the project, matches `locked_paths`, or falls outside
/// `allowed_targets` when specified.
pub fn apply_edits_safely(
    project_dir: &Path,
    edits: &[FileEdit],
    locked_paths: &[String],
    allowed_targets: Option<&[String]>,
) -> Result<Vec<String>> {
    let allowed_norm: Option<Vec<String>> = match allowed_targets {
        Some(targets) => {
            let mut out = Vec::with_capacity(targets.len());
            for t in targets {
                out.push(normalize_rel_path(t)?);
            }
            Some(out)
        }
        None => None,
    };

    // Validate ALL edits before writing ANY file so a bad batch never partially mutates disk.
    let mut validated = Vec::with_capacity(edits.len());
    for edit in edits {
        let norm = normalize_rel_path(&edit.path)?;
        if is_path_locked(&norm, locked_paths) {
            bail!("refused to modify locked path '{norm}'");
        }
        if let Some(allowed) = &allowed_norm {
            if !allowed.iter().any(|a| a == &norm) {
                bail!(
                    "refused to modify unpermitted file '{norm}' (allowed milestone target_files: {})",
                    allowed.join(", ")
                );
            }
        }
        validated.push((norm, &edit.content));
    }

    let mut applied = Vec::with_capacity(validated.len());
    for (norm, content) in validated {
        let full = project_dir.join(&norm);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create parent dirs for {}", full.display()))?;
        }
        std::fs::write(&full, content)
            .with_context(|| format!("failed to write edited file {}", full.display()))?;
        applied.push(norm);
    }

    Ok(applied)
}

/// Compute a deterministic SHA-256 hex digest over a sorted batch of [`FileEdit`]s
/// for deduplicating repeated failed patches in `WorkspaceState::failed_hashes`.
pub fn compute_patch_hash(edits: &[FileEdit]) -> String {
    let mut sorted: Vec<(&str, &str)> = edits
        .iter()
        .map(|e| (e.path.trim(), e.content.as_str()))
        .collect();
    sorted.sort_unstable();

    let mut hasher = Sha256::new();
    for (path, content) in sorted {
        hasher.update(path.as_bytes());
        hasher.update([0u8]);
        hasher.update(content.as_bytes());
        hasher.update([0xffu8]);
    }
    hex::encode(hasher.finalize())
}

/// Top-level configuration for [`ExecutionRunner`].
#[derive(Debug, Clone)]
pub struct ExecutionConfig {
    pub plan: PlanConfig,
    pub repair: RepairConfig,
    pub judge: JudgeConfig,
    pub enforce_target_files: bool,
    pub stop_on_milestone_failure: bool,
}

impl Default for ExecutionConfig {
    fn default() -> Self {
        Self {
            plan: PlanConfig::default(),
            repair: RepairConfig::default(),
            judge: JudgeConfig::disabled(),
            enforce_target_files: true,
            stop_on_milestone_failure: true,
        }
    }
}

/// Detailed execution record for a single milestone.
#[derive(Debug, Clone)]
pub struct MilestoneRunReport {
    pub milestone: PlannedMilestone,
    pub pre_checkpoint: String,
    pub build_outcome: BuildOutcome,
    pub initial_check: CheckReport,
    pub repair_outcome: Option<RepairOutcome>,
    pub judge_outcome: Option<JudgeOutcome>,
    pub final_passed: bool,
    pub final_snapshot: Option<String>,
}

/// Full end-to-end execution report returned by [`ExecutionRunner`].
#[derive(Debug, Clone)]
pub struct ExecutionReport {
    pub plan: MilestonePlan,
    pub milestone_runs: Vec<MilestoneRunReport>,
    pub all_passed: bool,
    pub final_state: WorkspaceState,
}

/// Top-level orchestrator driving the deterministic Sisu pipeline:
/// `plan -> build -> checker -> (repair / rollback) -> optional judge`
/// with `.sisu/state.toml` persistence and `.sisu/shadow.git` checkpoints.
pub struct ExecutionRunner {
    config: ExecutionConfig,
}

impl ExecutionRunner {
    pub fn new(config: ExecutionConfig) -> Self {
        Self { config }
    }

    /// Derive the deterministic [`SearchFilter`] scoped to a workspace's spec
    /// alone (explicit `shard_id` -> multi-dependency `active_shard_ids` ->
    /// explicit `framework` + `version` -> `language` fallback).
    pub fn search_filter_for_workspace(workspace_spec: &WorkspaceSpec) -> SearchFilter {
        if let Some(shard_id) = workspace_spec.shard_id.as_deref() {
            return SearchFilter::for_pack(shard_id);
        }
        if !workspace_spec.active_shard_ids.is_empty() {
            return SearchFilter::for_packs(&workspace_spec.active_shard_ids);
        }
        if let Some(fw) = workspace_spec.framework.as_deref() {
            return SearchFilter::for_framework(
                workspace_spec.language.slug(),
                fw,
                workspace_spec.framework_version.clone(),
            );
        }
        SearchFilter {
            pack_id: None,
            pack_ids: Vec::new(),
            language: Some(workspace_spec.language.slug().to_owned()),
            framework: None,
            version: None,
        }
    }

    /// Derive the deterministic [`SearchFilter`] for a workspace on disk,
    /// applying the 5-level scoping precedence:
    /// 1. Explicit single `workspace_spec.shard_id`
    /// 2. Persisted multi-dependency `workspace_spec.active_shard_ids`
    /// 3. Unpacked shards for `workspace_spec.language` in `<project_dir>/.sisu/shards/`
    /// 4. Explicit `workspace_spec.framework` (+ `framework_version`)
    /// 5. Language-only fallback
    pub fn search_filter_for_workspace_dir(
        workspace_spec: &WorkspaceSpec,
        project_dir: &Path,
    ) -> SearchFilter {
        if let Some(shard_id) = workspace_spec.shard_id.as_deref() {
            return SearchFilter::for_pack(shard_id);
        }
        if !workspace_spec.active_shard_ids.is_empty() {
            return SearchFilter::for_packs(&workspace_spec.active_shard_ids);
        }
        let lang_prefix = format!("{}_", workspace_spec.language.slug());
        if let Ok(unpacked) = list_unpacked_shards(project_dir) {
            let matching_lang: Vec<String> = unpacked
                .into_iter()
                .map(|name| normalize_shard_id(&name))
                .filter(|id| id.starts_with(&lang_prefix))
                .collect();
            if !matching_lang.is_empty() {
                return SearchFilter::for_packs(matching_lang);
            }
        }
        Self::search_filter_for_workspace(workspace_spec)
    }

    /// Run the full `plan -> build -> checker -> repair/rollback -> optional judge`
    /// pipeline on an initialized Sisu workspace using `llm` (and optional separate
    /// `judge_llm`; if `None` and `judge.enabled`, reuses `llm`).
    pub async fn run(
        &self,
        project_dir: &Path,
        language: &LanguageConfig,
        search: &SisuSearchEngine,
        llm: &dyn ExecutionLlm,
        judge_llm: Option<&dyn ExecutionLlm>,
    ) -> Result<ExecutionReport> {
        let workspace_spec = load_workspace_spec(project_dir)?;
        let mut state = load_workspace_state(project_dir)?;
        let search_filter = Self::search_filter_for_workspace_dir(&workspace_spec, project_dir);

        // 1. Plan phase + deterministic plan gate.
        let planner = PlanGenerator::new(self.config.plan.clone());
        let plan = planner
            .generate_and_validate(
                project_dir,
                &workspace_spec,
                &search_filter,
                search,
                llm,
                &mut state,
            )
            .await?;

        self.run_with_plan(
            project_dir,
            &workspace_spec,
            language,
            &search_filter,
            plan,
            search,
            llm,
            judge_llm,
            state,
        )
        .await
    }

    /// Execute an already-validated [`MilestonePlan`] across all milestones.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_with_plan(
        &self,
        project_dir: &Path,
        workspace_spec: &WorkspaceSpec,
        language: &LanguageConfig,
        search_filter: &SearchFilter,
        plan: MilestonePlan,
        search: &SisuSearchEngine,
        llm: &dyn ExecutionLlm,
        judge_llm: Option<&dyn ExecutionLlm>,
        mut state: WorkspaceState,
    ) -> Result<ExecutionReport> {
        let shadow_git = ShadowGit::new(project_dir);
        let (mut current_checkpoint, _) = shadow_git.ensure_initialized()?;

        let builder = BuildExecutor::new(self.config.enforce_target_files);
        let checker = MilestoneChecker::new();
        let mut repair_cfg = self.config.repair.clone();
        repair_cfg.enforce_target_files = self.config.enforce_target_files;
        let repair_loop = RepairLoop::new(repair_cfg);
        let mut judge_cfg = self.config.judge.clone();
        judge_cfg.enforce_target_files = self.config.enforce_target_files;
        let judge = MilestoneJudge::new(judge_cfg);

        let mut verified_files_so_far: Vec<String> = Vec::new();
        let mut milestone_runs = Vec::with_capacity(plan.milestones.len());
        let mut all_passed = true;

        for milestone in &plan.milestones {
            state.upsert_milestone(milestone.id.clone(), milestone.title.clone());
            state.start_milestone(&milestone.id, Some(current_checkpoint.clone()))?;
            save_workspace_state(project_dir, &state)?;

            // Forward real verified on-disk workspace state from prior passing milestones.
            let verified_ctx =
                VerifiedWorkspaceContext::from_disk(project_dir, &verified_files_so_far, &state);

            // 2. Build phase (hydrate full code + 1-hop prereqs via `build_fetch` & apply edits).
            let build_outcome = builder
                .execute_milestone(
                    project_dir,
                    workspace_spec,
                    milestone,
                    &verified_ctx,
                    search,
                    llm,
                )
                .await?;

            // Combine plan + build retrieval log IDs so `checker_passed` updates telemetry cleanly.
            let mut telemetry_ids = plan.plan_log_ids.clone();
            telemetry_ids.extend(&build_outcome.build_log_ids);

            // 3. Deterministic anti-hallucination & anti-cheating milestone checker.
            let initial_check = checker.verify_milestone(
                project_dir,
                workspace_spec,
                language,
                milestone,
                &current_checkpoint,
                &shadow_git,
                search,
                &telemetry_ids,
                &mut state,
                true,
            )?;

            let mut final_passed = initial_check.passed;
            let mut final_snapshot = initial_check.snapshot_commit.clone();
            let mut repair_outcome = None;

            // 4. Trigger bounded Repair Loop (with AST escalation & rollback) on checker failure.
            if !initial_check.passed {
                let outcome = repair_loop
                    .run(
                        project_dir,
                        workspace_spec,
                        language,
                        milestone,
                        &current_checkpoint,
                        &initial_check,
                        search_filter,
                        &shadow_git,
                        &checker,
                        search,
                        llm,
                        &mut state,
                    )
                    .await?;
                final_passed = outcome.recovered;
                if let Some(ref check) = outcome.final_check {
                    final_snapshot = check.snapshot_commit.clone();
                }
                repair_outcome = Some(outcome);
            }

            // 5. Optional Judge runs ONLY after `checker/` passes and when enabled.
            let mut judge_outcome = None;
            if final_passed && self.config.judge.enabled {
                if let Some(passing_snap) = final_snapshot.as_deref() {
                    let effective_judge = judge_llm.unwrap_or(llm);
                    let j_out = judge
                        .review_and_optionally_revise(
                            project_dir,
                            workspace_spec,
                            language,
                            milestone,
                            &current_checkpoint,
                            passing_snap,
                            &shadow_git,
                            &checker,
                            search,
                            llm,
                            effective_judge,
                            &mut state,
                        )
                        .await?;
                    if j_out.revision_passed_checker {
                        if let Some(ref rev_check) = j_out.revised_check {
                            if let Some(ref snap) = rev_check.snapshot_commit {
                                final_snapshot = Some(snap.clone());
                            }
                        }
                    }
                    judge_outcome = Some(j_out);
                }
            }

            let pre_checkpoint = current_checkpoint.clone();
            if final_passed {
                if let Some(ref snap) = final_snapshot {
                    current_checkpoint = snap.clone();
                }
                for f in &milestone.target_files {
                    if !verified_files_so_far.contains(f) {
                        verified_files_so_far.push(f.clone());
                    }
                }
            } else {
                all_passed = false;
            }

            milestone_runs.push(MilestoneRunReport {
                milestone: milestone.clone(),
                pre_checkpoint,
                build_outcome,
                initial_check,
                repair_outcome,
                judge_outcome,
                final_passed,
                final_snapshot,
            });

            if !final_passed && self.config.stop_on_milestone_failure {
                break;
            }
        }

        save_workspace_state(project_dir, &state)?;

        Ok(ExecutionReport {
            plan,
            milestone_runs,
            all_passed,
            final_state: state,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::Mutex;

    use super::*;
    use crate::sisu_execution::ast::EscalationLevel;
    use crate::sisu_execution::checker::MilestoneGateFailure;
    use crate::sisu_execution::plan::{PlanGateViolation, validate_plan};
    use crate::sisu_search::SearchPhase;
    use crate::sisu_specs::{
        ExecutionMode, FrameworkSpec, Language, LocalProvider, MilestoneStatus, ModeConfig,
        ModelConfig, ModelSource, ProjectLocation,
    };

    /// Deterministic scripted LLM recording every received prompt so tests can
    /// verify Plan metadata compactness, Build 1-hop prerequisites, Repair AST
    /// escalation prompts, and separate Judge prompts cleanly offline.
    struct ScriptedLlm {
        responses: Mutex<VecDeque<String>>,
        seen_prompts: Mutex<Vec<String>>,
    }

    impl ScriptedLlm {
        fn new(responses: Vec<&str>) -> Self {
            Self {
                responses: Mutex::new(responses.into_iter().map(str::to_owned).collect()),
                seen_prompts: Mutex::new(Vec::new()),
            }
        }

        fn prompts(&self) -> Vec<String> {
            self.seen_prompts.lock().unwrap().clone()
        }
    }

    impl ExecutionLlm for ScriptedLlm {
        fn complete<'a>(&'a self, prompt: &'a str) -> BoxFuture<'a, Result<String>> {
            self.seen_prompts.lock().unwrap().push(prompt.to_owned());
            let next = self.responses.lock().unwrap().pop_front();
            Box::pin(async move {
                next.ok_or_else(|| anyhow::anyhow!("ScriptedLlm ran out of scripted responses"))
            })
        }
    }

    const GENERIC_TEST_PACK: &str = r#"
{"index_id":"demo:1.0:base_record:01","pack_id":"python_demolib_1_0","language":"python","framework":"demolib","version":"1.0","kind":"symbol","topic":"core","symbol":"BaseRecord","description":"Core data record base helper.","helper":"Use BaseRecord helper methods for serialization.","code":"def serialize_record(obj):\n    return obj.to_dict()\n","error_tags":["TypeError"],"related_ids":[]}
{"index_id":"demo:1.0:range_rule:01","pack_id":"python_demolib_1_0","language":"python","framework":"demolib","version":"1.0","kind":"recipe","topic":"validation","symbol":"check_bounds","description":"Validate start <= end bounds cleanly.","helper":"Raise ValueError when end < start.","code":"UNIQUE_FULL_CODE_SENTINEL_999\ndef check_bounds(start: int, end: int) -> bool:\n    if end < start:\n        raise ValueError('end must be >= start')\n    return True\n","error_tags":["ValueError"],"related_ids":["demo:1.0:base_record:01"]}
{"index_id":"demo:1.0:legacy_dump_gotcha:01","pack_id":"python_demolib_1_0","language":"python","framework":"demolib","version":"1.0","kind":"gotcha","topic":"migration","symbol":"to_dict","description":"Legacy .legacy_dump() was removed; use .to_dict() instead.","helper":"Replace .legacy_dump() calls with .to_dict().","code":"return self.to_dict()","error_tags":["AttributeError","legacy_dump"],"related_ids":["demo:1.0:base_record:01"]}
"#;

    fn setup_python_test_workspace(
        label: &str,
        verify_cmds: Vec<String>,
    ) -> (PathBuf, PathBuf, LanguageConfig, ShadowGit, SisuSearchEngine) {
        let base = std::env::temp_dir().join(format!(
            "sisu-exec-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let project_dir = base.join("app");
        std::fs::create_dir_all(project_dir.join("src")).unwrap();
        std::fs::create_dir_all(project_dir.join("tests")).unwrap();
        std::fs::write(project_dir.join("src/__init__.py"), "").unwrap();

        let lang = LanguageConfig::new(Language::Python)
            .with_framework(FrameworkSpec::new("demolib", "1.0").unwrap())
            .with_verify_commands(verify_cmds);
        let spec = SisuSpec::new(
            ProjectLocation::new(&base, "app").unwrap(),
            ModelConfig::new(
                ModelSource::Local {
                    provider: LocalProvider::Ollama,
                    base_url: None,
                },
                "qwen2.5-coder:7b",
            )
            .unwrap(),
            lang.clone(),
            ModeConfig::new(ExecutionMode::Build, "implement bounds validation and serialization")
                .unwrap(),
        );
        crate::sisu_specs::workspace_state::init_sisu_dir(&project_dir, &spec).unwrap();
        let shadow_git = ShadowGit::new(&project_dir);
        shadow_git.init_baseline().unwrap();

        let mut search = SisuSearchEngine::open_in_memory().unwrap();
        search
            .ingest_jsonl_str(GENERIC_TEST_PACK, Some("demolib_1_0.jsonl"))
            .unwrap();

        (base, project_dir, lang, shadow_git, search)
    }

    #[test]
    fn plan_gate_rejects_locked_paths_fake_index_ids_and_missing_fields() {
        let mut search = SisuSearchEngine::open_in_memory().unwrap();
        search
            .ingest_jsonl_str(GENERIC_TEST_PACK, Some("demolib_1_0.jsonl"))
            .unwrap();

        let locked = vec!["tests/".to_owned(), ".sisu/".to_owned()];

        let bad_milestones = vec![
            PlannedMilestone {
                id: "m1".to_owned(),
                title: "Cheat by editing locked tests".to_owned(),
                description: "modify tests".to_owned(),
                target_files: vec!["tests/test_app.py".to_owned(), ".sisu/spec.toml".to_owned()],
                expected_symbols: vec!["check_bounds".to_owned()],
                shard_index_ids: vec!["hallucinated:9.9:does_not_exist".to_owned()],
            },
            PlannedMilestone {
                id: "m2".to_owned(),
                title: "Missing symbols and target files".to_owned(),
                description: "empty".to_owned(),
                target_files: vec![],
                expected_symbols: vec![],
                shard_index_ids: vec![],
            },
        ];

        let violations = validate_plan(&bad_milestones, &locked, &search, 8).unwrap();
        assert!(violations.iter().any(|v| matches!(
            v,
            PlanGateViolation::InvalidOrLockedTargetPath { path, .. } if path == "tests/test_app.py"
        )));
        assert!(violations.iter().any(|v| matches!(
            v,
            PlanGateViolation::InvalidOrLockedTargetPath { path, .. } if path == ".sisu/spec.toml"
        )));
        assert!(violations.iter().any(|v| matches!(
            v,
            PlanGateViolation::UnknownShardIndexId { index_id, .. } if index_id == "hallucinated:9.9:does_not_exist"
        )));
        assert!(violations.iter().any(|v| matches!(
            v,
            PlanGateViolation::EmptyTargetFiles { milestone_id } if milestone_id == "m2"
        )));
        assert!(violations.iter().any(|v| matches!(
            v,
            PlanGateViolation::EmptyExpectedSymbols { milestone_id } if milestone_id == "m2"
        )));

        // Valid milestone passes with zero violations.
        let valid = vec![PlannedMilestone {
            id: "m1".to_owned(),
            title: "Implement bounds checker".to_owned(),
            description: "Add check_bounds".to_owned(),
            target_files: vec!["src/bounds.py".to_owned()],
            expected_symbols: vec!["check_bounds".to_owned()],
            shard_index_ids: vec!["demo:1.0:range_rule:01".to_owned()],
        }];
        assert!(validate_plan(&valid, &locked, &search, 8).unwrap().is_empty());
    }

    #[test]
    fn checker_enforces_non_empty_diff_anti_stub_ast_lock_and_snapshots_only_on_pass() {
        let (base, project_dir, lang, shadow_git, search) = setup_python_test_workspace(
            "checker-lock",
            vec![r#"python3 -c "import sys; sys.path.insert(0, 'src'); import bounds; assert bounds.check_bounds(1, 5) is True""#.to_owned()],
        );
        let ws_spec = load_workspace_spec(&project_dir).unwrap();
        let mut state = load_workspace_state(&project_dir).unwrap();
        let baseline = shadow_git.head_commit().unwrap().unwrap();

        let milestone = PlannedMilestone {
            id: "m1".to_owned(),
            title: "Bounds validator".to_owned(),
            description: "Implement check_bounds".to_owned(),
            target_files: vec!["src/bounds.py".to_owned()],
            expected_symbols: vec!["check_bounds".to_owned()],
            shard_index_ids: vec!["demo:1.0:range_rule:01".to_owned()],
        };
        state.upsert_milestone("m1", "Bounds validator");
        state.start_milestone("m1", Some(baseline.clone())).unwrap();

        let checker = MilestoneChecker::new();

        // 1. No file edits -> fails EmptyDiff + MissingTargetFile; no snapshot taken.
        let r1 = checker
            .verify_milestone(
                &project_dir,
                &ws_spec,
                &lang,
                &milestone,
                &baseline,
                &shadow_git,
                &search,
                &[],
                &mut state,
                true,
            )
            .unwrap();
        assert!(!r1.passed);
        assert!(r1.snapshot_commit.is_none());
        assert!(r1
            .failures
            .iter()
            .any(|f| matches!(f, MilestoneGateFailure::EmptyDiff { .. })));

        // 2. Stub body (`pass`) -> fails anti-stub AST gate even though file changed.
        std::fs::write(
            project_dir.join("src/bounds.py"),
            "def check_bounds(start: int, end: int) -> bool:\n    pass\n",
        )
        .unwrap();
        let r2 = checker
            .verify_milestone(
                &project_dir,
                &ws_spec,
                &lang,
                &milestone,
                &baseline,
                &shadow_git,
                &search,
                &[],
                &mut state,
                true,
            )
            .unwrap();
        assert!(!r2.passed);
        assert!(r2.snapshot_commit.is_none());
        assert!(r2.failures.iter().any(|f| matches!(
            f,
            MilestoneGateFailure::MissingOrStubSymbol { symbol, reason, .. }
            if symbol == "check_bounds" && reason.contains("pass")
        )));

        // 3. Real implementation -> passes all 3 gates, creates shadow.git snapshot & completes milestone!
        std::fs::write(
            project_dir.join("src/bounds.py"),
            "def check_bounds(start: int, end: int) -> bool:\n    if end < start:\n        raise ValueError('bad')\n    return True\n",
        )
        .unwrap();
        let r3 = checker
            .verify_milestone(
                &project_dir,
                &ws_spec,
                &lang,
                &milestone,
                &baseline,
                &shadow_git,
                &search,
                &[],
                &mut state,
                true,
            )
            .unwrap();
        assert!(r3.passed, "expected pass, failures: {:?}", r3.failures);
        let snap = r3.snapshot_commit.as_deref().unwrap();
        assert_ne!(snap, baseline);
        assert!(shadow_git.is_clean().unwrap());
        assert_eq!(
            state.milestone("m1").unwrap().status,
            MilestoneStatus::Completed
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn repair_escalates_ast_scopes_prechecks_syntax_dedups_failed_hashes_and_updates_rerank_logs() {
        let (base, project_dir, lang, _shadow_git, search) = setup_python_test_workspace(
            "repair-escalation",
            vec![r#"python3 -c "import sys; sys.path.insert(0, 'src'); import records; r = records.RecordBox(42); assert r.export() == {'value': 42}""#.to_owned()],
        );

        let plan_json = r#"{
          "milestones": [
            {
              "id": "m1",
              "title": "Implement RecordBox export",
              "description": "Create RecordBox with to_dict and export",
              "target_files": ["src/records.py"],
              "expected_symbols": ["RecordBox", "RecordBox.export"],
              "shard_index_ids": ["demo:1.0:range_rule:01"]
            }
          ]
        }"#;

        // Build emits a bug calling `.legacy_dump()` instead of `.to_dict()`.
        let buggy_build = r#"{
          "edits": [{
            "path": "src/records.py",
            "content": "class RecordBox:\n    def __init__(self, value: int):\n        self.value = value\n\n    def to_dict(self) -> dict:\n        return {'value': self.value}\n\n    def export(self) -> dict:\n        return self.legacy_dump()\n"
          }]
        }"#;

        // Repair Attempt 1 (Level 1 LocalSlice): broken Python syntax -> caught by Tree-sitter pre-check!
        let broken_syntax_patch = r#"{
          "edits": [{
            "path": "src/records.py",
            "content": "class RecordBox:\n    def export(self:\n        return self.to_dict()\n"
          }]
        }"#;

        // Repair Attempt 2 (Level 2 EnclosingScope): repeats exact same broken patch -> skipped via failed_hashes dedup!
        let duplicate_patch = broken_syntax_patch;

        // Repair Attempt 3 (Level 3 ParentContainer): fixed using `.to_dict()` from gotcha repair_lookup!
        let fixed_patch = r#"{
          "edits": [{
            "path": "src/records.py",
            "content": "class RecordBox:\n    def __init__(self, value: int):\n        self.value = value\n\n    def to_dict(self) -> dict:\n        return {'value': self.value}\n\n    def export(self) -> dict:\n        return self.to_dict()\n"
          }]
        }"#;

        let llm = ScriptedLlm::new(vec![
            plan_json,
            buggy_build,
            broken_syntax_patch,
            duplicate_patch,
            fixed_patch,
        ]);

        let runner = ExecutionRunner::new(ExecutionConfig::default());
        let report = runner
            .run(&project_dir, &lang, &search, &llm, None)
            .await
            .unwrap();

        assert!(report.all_passed);
        assert_eq!(report.milestone_runs.len(), 1);
        let run = &report.milestone_runs[0];
        assert!(!run.initial_check.passed);

        // Verify progressive AST escalation across Attempts 1 -> 2 -> 3, syntax precheck, and dedup.
        let repair = run.repair_outcome.as_ref().unwrap();
        assert!(repair.recovered);
        assert_eq!(repair.attempts.len(), 3);
        assert_eq!(repair.attempts[0].escalation_level, EscalationLevel::LocalSlice);
        assert!(repair.attempts[0].syntax_precheck_failed);
        assert_eq!(repair.attempts[1].escalation_level, EscalationLevel::EnclosingScope);
        assert!(repair.attempts[1].skipped_duplicate);
        assert_eq!(repair.attempts[2].escalation_level, EscalationLevel::ParentContainer);
        assert!(repair.attempts[2].checker_passed);
        assert!(repair.attempts[2].related_prereqs_count >= 1);

        // Verify Plan prompt had metadata ONLY (no full code sentinel!), while Build prompt had full code + 1-hop prereq!
        let prompts = llm.prompts();
        assert!(!prompts[0].contains("UNIQUE_FULL_CODE_SENTINEL_999"));
        assert!(prompts[1].contains("UNIQUE_FULL_CODE_SENTINEL_999"));
        assert!(prompts[1].contains("Prerequisite [demo:1.0:base_record:01]"));

        // Verify Repair prompt received the gotcha snippet from `repair_lookup`.
        assert!(prompts[2].contains("legacy_dump_gotcha"));

        // Verify SQLite `rerank_logs` recorded plan/build/repair phases and updated `checker_passed`.
        let logs = search
            .db()
            .list_rerank_logs(Some("python_demolib_1_0"), 30)
            .unwrap();
        assert!(logs.iter().any(|l| l.phase == SearchPhase::Plan));
        assert!(logs.iter().any(|l| l.phase == SearchPhase::Build));
        assert!(
            logs.iter()
                .any(|l| l.phase == SearchPhase::Repair && l.checker_passed == Some(true))
        );
        assert!(
            logs.iter()
                .any(|l| l.phase == SearchPhase::Repair && l.checker_passed == Some(false))
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn repair_rolls_back_shadow_git_cleanly_when_retries_exhausted() {
        let (base, project_dir, lang, shadow_git, search) = setup_python_test_workspace(
            "repair-rollback",
            vec![r#"python3 -c "import sys; sys.path.insert(0, 'src'); import broken; assert broken.compute() == 100""#.to_owned()],
        );
        let baseline = shadow_git.head_commit().unwrap().unwrap();

        let plan_json = r#"{
          "milestones": [{
            "id": "m1",
            "title": "Compute value",
            "description": "Return 100",
            "target_files": ["src/broken.py"],
            "expected_symbols": ["compute"],
            "shard_index_ids": []
          }]
        }"#;
        let bad_1 = r#"{"edits":[{"path":"src/broken.py","content":"def compute() -> int:\n    return 1\n"}]}"#;
        let bad_2 = r#"{"edits":[{"path":"src/broken.py","content":"def compute() -> int:\n    return 2\n"}]}"#;
        let bad_3 = r#"{"edits":[{"path":"src/broken.py","content":"def compute() -> int:\n    return 3\n"}]}"#;

        let llm = ScriptedLlm::new(vec![plan_json, bad_1, bad_2, bad_3]);
        let mut cfg = ExecutionConfig::default();
        cfg.repair.max_retries = 2;

        let report = ExecutionRunner::new(cfg)
            .run(&project_dir, &lang, &search, &llm, None)
            .await
            .unwrap();

        assert!(!report.all_passed);
        let repair = report.milestone_runs[0].repair_outcome.as_ref().unwrap();
        assert!(!repair.recovered);
        assert_eq!(repair.rolled_back_to.as_deref(), Some(baseline.as_str()));

        // Working tree was rolled back cleanly: `src/broken.py` removed, `.sisu/` preserved!
        assert!(!project_dir.join("src/broken.py").exists());
        assert!(project_dir.join(".sisu/spec.toml").is_file());
        assert!(shadow_git.is_clean().unwrap());
        assert_eq!(
            report.final_state.milestone("m1").unwrap().status,
            MilestoneStatus::RolledBack
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn optional_judge_runs_after_checker_passes_and_supports_one_bounded_revision() {
        let (base, project_dir, lang, shadow_git, search) = setup_python_test_workspace(
            "optional-judge",
            vec![r#"python3 -c "import sys; sys.path.insert(0, 'src'); import math_ops; assert math_ops.add(2, 3) == 5""#.to_owned()],
        );

        let plan_json = r#"{
          "milestones": [{
            "id": "m1",
            "title": "Add numbers",
            "description": "Implement general add(a, b)",
            "target_files": ["src/math_ops.py"],
            "expected_symbols": ["add"],
            "shard_index_ids": []
          }]
        }"#;
        // Builder cheats by hardcoding `return 5` (passes the narrow test!).
        let hardcoded_build = r#"{"edits":[{"path":"src/math_ops.py","content":"def add(a: int, b: int) -> int:\n    return 5\n"}]}"#;
        // Builder's single bounded revision fixes the hardcoding.
        let proper_revision = r#"{"edits":[{"path":"src/math_ops.py","content":"def add(a: int, b: int) -> int:\n    return a + b\n"}]}"#;

        let builder_llm = ScriptedLlm::new(vec![plan_json, hardcoded_build, proper_revision]);

        // Separate Judge LLM catches the hardcoding on first review and approves after 1 revision.
        let judge_reject = r#"{"approved":false,"issues":["add() hardcodes return 5 instead of summing a + b"],"suggested_revision":"Return a + b"}"#;
        let judge_approve = r#"{"approved":true,"issues":[],"suggested_revision":null}"#;
        let judge_llm = ScriptedLlm::new(vec![judge_reject, judge_approve]);

        let mut cfg = ExecutionConfig::default();
        cfg.judge = JudgeConfig::enabled_reusing_primary(Some(
            "Reject any hardcoded return constants.".to_owned(),
        ));

        let report = ExecutionRunner::new(cfg)
            .run(&project_dir, &lang, &search, &builder_llm, Some(&judge_llm))
            .await
            .unwrap();

        assert!(report.all_passed);
        let j_out = report.milestone_runs[0].judge_outcome.as_ref().unwrap();
        assert!(!j_out.initial_verdict.approved);
        assert!(j_out.revision_attempted);
        assert!(j_out.revision_passed_checker);
        assert!(!j_out.rolled_back_failed_revision);
        assert!(j_out.final_verdict.approved);

        // Verify custom user judge prompt was passed to the separate judge LLM.
        assert!(judge_llm.prompts()[0].contains("Reject any hardcoded return constants."));

        // Final file on disk has the real non-hardcoded implementation & clean snapshot.
        let final_code = std::fs::read_to_string(project_dir.join("src/math_ops.py")).unwrap();
        assert!(final_code.contains("return a + b"));
        assert!(shadow_git.is_clean().unwrap());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn judge_rolls_back_revision_if_revision_breaks_checker() {
        let (base, project_dir, lang, shadow_git, search) = setup_python_test_workspace(
            "judge-safe-rollback",
            vec![r#"python3 -c "import sys; sys.path.insert(0, 'src'); import math_ops; assert math_ops.double(4) == 8""#.to_owned()],
        );

        let plan_json = r#"{
          "milestones": [{
            "id": "m1",
            "title": "Double value",
            "description": "Return n * 2",
            "target_files": ["src/math_ops.py"],
            "expected_symbols": ["double"],
            "shard_index_ids": []
          }]
        }"#;
        let good_build = r#"{"edits":[{"path":"src/math_ops.py","content":"def double(n: int) -> int:\n    return n * 2\n"}]}"#;
        // Revision accidentally breaks the test.
        let broken_revision = r#"{"edits":[{"path":"src/math_ops.py","content":"def double(n: int) -> int:\n    return n * 3\n"}]}"#;

        let builder_llm = ScriptedLlm::new(vec![plan_json, good_build, broken_revision]);
        let judge_llm = ScriptedLlm::new(vec![
            r#"{"approved":false,"issues":["Add clearer expression"],"suggested_revision":"Rewrite body"}"#,
        ]);

        let mut cfg = ExecutionConfig::default();
        cfg.judge = JudgeConfig::enabled_reusing_primary(None);

        let report = ExecutionRunner::new(cfg)
            .run(&project_dir, &lang, &search, &builder_llm, Some(&judge_llm))
            .await
            .unwrap();

        assert!(report.all_passed);
        let j_out = report.milestone_runs[0].judge_outcome.as_ref().unwrap();
        assert!(j_out.revision_attempted);
        assert!(!j_out.revision_passed_checker);
        assert!(j_out.rolled_back_failed_revision);

        // Original passing code (`n * 2`) and Completed milestone status were restored safely!
        let disk_code = std::fs::read_to_string(project_dir.join("src/math_ops.py")).unwrap();
        assert!(disk_code.contains("return n * 2"));
        assert!(shadow_git.is_clean().unwrap());
        assert_eq!(
            report.final_state.milestone("m1").unwrap().status,
            MilestoneStatus::Completed
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn multi_milestone_forwards_verified_on_disk_symbols_and_checkpoints_sequentially() {
        let (base, project_dir, lang, shadow_git, search) = setup_python_test_workspace(
            "multi-milestone",
            vec![r#"python3 -c "import sys; sys.path.insert(0, 'src'); import core_ops; assert core_ops.normalize(3) == 6" && true"#.replace(" && true", "")],
        );
        // Set verify command checking both modules once present (core_ops always checked; consumer checked if created).
        let verify_script = r#"python3 -c "import os, sys; sys.path.insert(0, 'src'); import core_ops; assert core_ops.normalize(3) == 6; (exec('import consumer; assert consumer.run_pipeline(3) == 7') if os.path.exists('src/consumer.py') else None)""#;
        let lang = lang.with_verify_commands(vec![verify_script.to_owned()]);
        let spec = SisuSpec::new(
            ProjectLocation::new(&base, "app").unwrap(),
            ModelConfig::new(
                ModelSource::Local {
                    provider: LocalProvider::Ollama,
                    base_url: None,
                },
                "qwen2.5-coder:7b",
            )
            .unwrap(),
            lang.clone(),
            ModeConfig::new(ExecutionMode::Build, "build core_ops and consumer pipeline").unwrap(),
        );
        crate::sisu_specs::workspace_state::write_workspace_spec(&project_dir, &spec).unwrap();

        let plan_json = r#"{
          "milestones": [
            {
              "id": "m1",
              "title": "Implement core_ops.normalize",
              "description": "Double input values",
              "target_files": ["src/core_ops.py"],
              "expected_symbols": ["normalize"],
              "shard_index_ids": ["demo:1.0:range_rule:01"]
            },
            {
              "id": "m2",
              "title": "Implement consumer.run_pipeline",
              "description": "Call core_ops.normalize and add 1",
              "target_files": ["src/consumer.py"],
              "expected_symbols": ["run_pipeline"],
              "shard_index_ids": []
            }
          ]
        }"#;
        let m1_build = r#"{"edits":[{"path":"src/core_ops.py","content":"def normalize(x: int) -> int:\n    return x * 2\n"}]}"#;
        let m2_build = r#"{"edits":[{"path":"src/consumer.py","content":"from core_ops import normalize\n\ndef run_pipeline(x: int) -> int:\n    return normalize(x) + 1\n"}]}"#;

        let llm = ScriptedLlm::new(vec![plan_json, m1_build, m2_build]);
        let report = ExecutionRunner::new(ExecutionConfig::default())
            .run(&project_dir, &lang, &search, &llm, None)
            .await
            .unwrap();

        assert!(report.all_passed);
        assert_eq!(report.milestone_runs.len(), 2);
        let snap1 = report.milestone_runs[0].final_snapshot.as_deref().unwrap();
        let snap2 = report.milestone_runs[1].final_snapshot.as_deref().unwrap();
        assert_ne!(snap1, snap2);
        assert_eq!(report.milestone_runs[1].pre_checkpoint, snap1);

        // Verify Milestone 2's prompt received verified on-disk symbol `normalize` from Milestone 1!
        let m2_prompt = &llm.prompts()[2];
        assert!(m2_prompt.contains("src/core_ops.py"));
        assert!(m2_prompt.contains("def normalize(x: int) -> int:"));

        assert_eq!(
            report.final_state.milestone("m1").unwrap().status,
            MilestoneStatus::Completed
        );
        assert_eq!(
            report.final_state.milestone("m2").unwrap().status,
            MilestoneStatus::Completed
        );
        assert!(shadow_git.is_clean().unwrap());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn explicit_framework_and_multi_dependency_scoping_align_with_packed_shards() {
        use crate::sisu_search::build_shard_archive_from_jsonl;
        use crate::sisu_specs::{LoadOverrides, ShardMatchOutcome, ShardUnpackStatus};

        let base = std::env::temp_dir().join(format!(
            "sisu-exec-scoping-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let home = SisuHome::from_dir(base.join("sisu-home")).unwrap();
        home.ensure_initialized().unwrap();
        let shards_store = home.shards_dir();

        // Build 3 packed shards with colon-delimited `pack_id`s in source JSONL to prove
        // canonical normalization across archives, pack_meta.json, SQLite, and SearchFilter.
        let mk_pack = |filename: &str, jsonl: &str, archive_name: &str| {
            let src = base.join(filename);
            std::fs::write(&src, jsonl).unwrap();
            build_shard_archive_from_jsonl(&src, &shards_store.join(archive_name)).unwrap()
        };

        let meta_alpha = mk_pack(
            "alpha.jsonl",
            r#"{"index_id":"alpha:2.4:schema_guard:01","pack_id":"python:alpha:2.4","language":"python","framework":"alpha","version":"2.4","kind":"recipe","topic":"validation","symbol":"schema_guard","description":"Validate payloads with alpha schema_guard.","helper":"Use schema_guard for strict inputs.","code":"def schema_guard(x): return x","error_tags":["ValidationError","extra_forbidden"],"related_ids":[]}"#,
            "python_alpha_2_4.tar.zst",
        );
        assert_eq!(meta_alpha.pack_id, "python_alpha_2_4");

        let meta_beta = mk_pack(
            "beta.jsonl",
            r#"{"index_id":"beta:1.2:async_pool:01","pack_id":"python/beta/1.2.3","language":"python","framework":"beta","version":"1.2.3","kind":"symbol","topic":"http","symbol":"AsyncPool","description":"Manage pooled async client connections.","helper":"Use AsyncPool context manager.","code":"async with AsyncPool() as pool: ...","error_tags":["TimeoutError"],"related_ids":[]}"#,
            "python_beta_1_2.tar.zst",
        );
        assert_eq!(meta_beta.pack_id, "python_beta_1_2");

        let meta_gamma = mk_pack(
            "gamma.jsonl",
            r#"{"index_id":"gamma:3.0:unrelated_guard:01","pack_id":"python:gamma:3.0","language":"python","framework":"gamma","version":"3.0","kind":"recipe","topic":"validation","symbol":"schema_guard","description":"Unrelated gamma schema_guard helper.","helper":"Should never leak into alpha/beta workspaces.","code":"def gamma_guard(): pass","error_tags":["ValidationError","extra_forbidden"],"related_ids":[]}"#,
            "python_gamma_3_0.tar.zst",
        );
        assert_eq!(meta_gamma.pack_id, "python_gamma_3_0");

        // --- Case 1: Explicit `--framework alpha@2.4.9` matches `python_alpha_2_4.tar.zst` ---
        let explicit_dir = base.join("explicit-app");
        std::fs::create_dir_all(explicit_dir.join(".venv/bin")).unwrap();
        std::fs::write(explicit_dir.join(".venv/bin/pytest"), "#!/bin/sh\n").unwrap();
        std::fs::write(explicit_dir.join("requirements.txt"), "alpha==2.4.9\nbeta==1.2.3\n")
            .unwrap();

        let explicit_loaded = SisuSpec::load_workspace_with_home(
            &explicit_dir,
            LoadOverrides {
                language: Some(Language::Python),
                framework: Some(FrameworkSpec::new("alpha", "2.4.9").unwrap()),
                user_prompt: Some("validate input with schema_guard".to_owned()),
                ..Default::default()
            },
            &home,
        )
        .unwrap();
        assert!(matches!(
            explicit_loaded.shard_status,
            ShardUnpackStatus::Unpacked { ref shard_id, .. } if shard_id == "python_alpha_2_4"
        ));
        assert_eq!(explicit_loaded.active_shard_ids, vec!["python_alpha_2_4"]);

        let explicit_ws = load_workspace_spec(&explicit_dir).unwrap();
        assert_eq!(explicit_ws.shard_id.as_deref(), Some("python_alpha_2_4"));
        assert_eq!(explicit_ws.active_shard_ids, vec!["python_alpha_2_4"]);

        let mut explicit_search = SisuSearchEngine::open_workspace(&explicit_dir).unwrap();
        // Also ingest gamma into the DB to verify scoping isolates strictly to alpha.
        explicit_search
            .ingest_jsonl_file(&base.join("gamma.jsonl"))
            .unwrap();
        let explicit_filter =
            ExecutionRunner::search_filter_for_workspace_dir(&explicit_ws, &explicit_dir);
        assert_eq!(explicit_filter.effective_pack_ids(), vec!["python_alpha_2_4"]);

        let explicit_hits = explicit_search
            .plan_lookup("schema_guard validate", &explicit_filter, 5)
            .unwrap();
        assert_eq!(explicit_hits.hits.len(), 1);
        assert_eq!(explicit_hits.hits[0].index_id, "alpha:2.4:schema_guard:01");

        // --- Case 2: Multi-dependency auto-detection (no explicit `--framework`) ---
        let multi_dir = base.join("multi-dep-app");
        std::fs::create_dir_all(multi_dir.join(".venv/bin")).unwrap();
        std::fs::write(multi_dir.join(".venv/bin/pytest"), "#!/bin/sh\n").unwrap();
        std::fs::write(
            multi_dir.join("requirements.txt"),
            "beta==1.2.3\nalpha==2.4.9\nmissinglib==9.9.0\n",
        )
        .unwrap();

        let multi_loaded = SisuSpec::load_workspace_with_home(
            &multi_dir,
            LoadOverrides {
                language: Some(Language::Python),
                user_prompt: Some("use schema_guard and AsyncPool".to_owned()),
                ..Default::default()
            },
            &home,
        )
        .unwrap();

        // Matched alpha + beta; warned on missinglib without failing workspace setup.
        assert_eq!(multi_loaded.dependency_matches.len(), 3);
        assert!(multi_loaded
            .dependency_matches
            .iter()
            .any(|m| m.outcome == ShardMatchOutcome::Matched("python_alpha_2_4".to_owned())));
        assert!(multi_loaded
            .dependency_matches
            .iter()
            .any(|m| m.outcome == ShardMatchOutcome::Matched("python_beta_1_2".to_owned())));
        assert!(multi_loaded
            .dependency_matches
            .iter()
            .any(|m| matches!(m.outcome, ShardMatchOutcome::Unmatched(ref w) if w.contains("missinglib"))));

        // Active shard IDs persisted in deterministic sorted order.
        let multi_ws = load_workspace_spec(&multi_dir).unwrap();
        assert_eq!(multi_ws.shard_id, None);
        assert_eq!(
            multi_ws.active_shard_ids,
            vec!["python_alpha_2_4", "python_beta_1_2"]
        );

        let mut multi_search = SisuSearchEngine::open_workspace(&multi_dir).unwrap();
        // Ingest unrelated gamma pack into the shared DB; multi-dep filter must exclude it!
        multi_search
            .ingest_jsonl_file(&base.join("gamma.jsonl"))
            .unwrap();

        let multi_filter =
            ExecutionRunner::search_filter_for_workspace_dir(&multi_ws, &multi_dir);
        assert_eq!(
            multi_filter.effective_pack_ids(),
            vec!["python_alpha_2_4", "python_beta_1_2"]
        );

        let alpha_plan = multi_search
            .plan_lookup("schema_guard", &multi_filter, 5)
            .unwrap();
        assert_eq!(alpha_plan.hits.len(), 1);
        assert_eq!(alpha_plan.hits[0].index_id, "alpha:2.4:schema_guard:01");

        let beta_plan = multi_search
            .plan_lookup("AsyncPool pooled client", &multi_filter, 5)
            .unwrap();
        assert_eq!(beta_plan.hits.len(), 1);
        assert_eq!(beta_plan.hits[0].index_id, "beta:1.2:async_pool:01");

        // Build fetch works immediately for both hydrated shards without manual pre-seeding.
        assert!(multi_search
            .build_fetch("alpha:2.4:schema_guard:01")
            .unwrap()
            .is_some());
        assert!(multi_search
            .build_fetch("beta:1.2:async_pool:01")
            .unwrap()
            .is_some());

        let _ = std::fs::remove_dir_all(&base);
    }
}
