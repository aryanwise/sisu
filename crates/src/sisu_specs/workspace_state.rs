use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::sisu_specs::SisuSpec;
use crate::sisu_specs::language_config::{Language, LanguageConfig};
use crate::sisu_specs::mode_config::ExecutionMode;
use crate::sisu_specs::shards::FrameworkSpec;

pub const SISU_DIR_NAME: &str = ".sisu";
pub const SPEC_FILE_NAME: &str = "spec.toml";
pub const STATE_FILE_NAME: &str = "state.toml";
pub const SHARDS_DIR_NAME: &str = "shards";
pub const MAX_COMPLETED_STEPS: usize = 5;

/// Read-only execution anchor stored at `<project_root>/.sisu/spec.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSpec {
    pub goal: String,
    pub language: Language,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub framework: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub framework_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shard_id: Option<String>,
    /// Canonical shard IDs active for this workspace (explicit `--framework` or
    /// sorted auto-detected manifest dependency matches).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_shard_ids: Vec<String>,
    pub mode: ExecutionMode,
    pub model_source: String,
    pub model_name: String,
    pub verify_cmd: String,
    /// Ordered list of deterministic verification commands run inside the isolated
    /// project environment (e.g. type checker + test suite).
    #[serde(default)]
    pub verify_cmds: Vec<String>,
    pub locked_paths: Vec<String>,
}

impl WorkspaceSpec {
    pub fn from_spec(spec: &SisuSpec) -> Self {
        Self {
            goal: spec.mode.user_prompt.clone(),
            mode: spec.mode.mode,
            model_source: spec.model.source.spec_label(),
            model_name: spec.model.model_name.clone(),
            ..Self::for_language(&spec.language)
        }
    }

    pub(crate) fn for_language(language: &LanguageConfig) -> Self {
        let framework = language.framework.as_ref().map(|fw| fw.name.clone());
        let framework_version = language.framework.as_ref().map(|fw| fw.version.clone());
        let shard_id = language.shard_id();
        let active_shard_ids = shard_id.clone().into_iter().collect();
        let verify_cmds = language.verify_commands();
        let verify_cmd = verify_cmds
            .first()
            .cloned()
            .unwrap_or_else(|| language.verify_command().to_owned());

        Self {
            goal: String::new(),
            language: language.language,
            framework,
            framework_version,
            shard_id,
            active_shard_ids,
            mode: ExecutionMode::default(),
            model_source: String::new(),
            model_name: String::new(),
            verify_cmd,
            verify_cmds,
            locked_paths: vec!["tests/".to_owned(), ".sisu/".to_owned()],
        }
    }

    /// Return the ordered verification commands, falling back to `verify_cmd` for
    /// older `.sisu/spec.toml` files that predate `verify_cmds`.
    pub fn effective_verify_cmds(&self) -> Vec<String> {
        if !self.verify_cmds.is_empty() {
            return self.verify_cmds.clone();
        }
        if !self.verify_cmd.trim().is_empty() {
            return vec![self.verify_cmd.clone()];
        }
        Vec::new()
    }

    /// Reconstruct the optional [`FrameworkSpec`] recorded in `.sisu/spec.toml`.
    pub fn framework_spec(&self) -> Result<Option<FrameworkSpec>> {
        match (&self.framework, &self.framework_version) {
            (Some(name), Some(version)) => Ok(Some(FrameworkSpec::new(name, version)?)),
            (None, None) => Ok(None),
            _ => bail!(
                "incomplete framework configuration in .sisu/spec.toml: both 'framework' and 'framework_version' must be set together"
            ),
        }
    }
}

/// Lifecycle status of a single execution milestone in `.sisu/state.toml`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MilestoneStatus {
    #[default]
    Pending,
    InProgress,
    Completed,
    Failed,
    RolledBack,
}

/// Compact persisted diagnostic summary for a single repair retry attempt in `.sisu/state.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepairAttemptLog {
    pub attempt: u32,
    pub escalation_level: String,
    pub parse_ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parse_error: Option<String>,
    pub syntax_precheck_failed: bool,
    pub skipped_duplicate: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verifier_exit_codes: Vec<i32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gate_failures: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch_hash: Option<String>,
    pub checker_passed: bool,
}

/// Typed milestone tracking entry persisted in `<project_root>/.sisu/state.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MilestoneRecord {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub status: MilestoneStatus,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_failed_phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repair_diagnostics: Vec<RepairAttemptLog>,
}

/// Rolling JIT execution state stored at `<project_root>/.sisu/state.toml`.
///
/// `completed_steps` is capped at the last 5 one-line summaries during execution.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceState {
    #[serde(default)]
    pub completed_steps: Vec<String>,
    #[serde(default)]
    pub failed_hashes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_milestone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_failed_phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default)]
    pub milestones: Vec<MilestoneRecord>,
}

impl WorkspaceState {
    /// Append a one-line completed step summary, capping history at [`MAX_COMPLETED_STEPS`].
    pub fn record_completed_step(&mut self, summary: impl Into<String>) {
        let cleaned = summary.into().trim().to_owned();
        if cleaned.is_empty() {
            return;
        }
        self.completed_steps.push(cleaned);
        if self.completed_steps.len() > MAX_COMPLETED_STEPS {
            let drain_count = self.completed_steps.len() - MAX_COMPLETED_STEPS;
            self.completed_steps.drain(..drain_count);
        }
    }

    /// Record a failed attempt hash. Returns `true` if newly seen, or `false` if
    /// already recorded (useful for detecting repeated failure loops).
    pub fn record_failed_hash(&mut self, hash: impl Into<String>) -> bool {
        let cleaned = hash.into().trim().to_owned();
        if cleaned.is_empty() || self.failed_hashes.iter().any(|h| h == &cleaned) {
            return false;
        }
        self.failed_hashes.push(cleaned);
        true
    }

    /// Register a new milestone or update an existing milestone's title.
    pub fn upsert_milestone(
        &mut self,
        id: impl Into<String>,
        title: impl Into<String>,
    ) -> &mut MilestoneRecord {
        let id = id.into();
        let title = title.into();
        if let Some(pos) = self.milestones.iter().position(|m| m.id == id) {
            self.milestones[pos].title = title;
            &mut self.milestones[pos]
        } else {
            self.milestones.push(MilestoneRecord {
                id,
                title,
                status: MilestoneStatus::Pending,
                attempts: 0,
                checkpoint_commit: None,
                last_error_hash: None,
                last_failed_phase: None,
                last_error: None,
                repair_diagnostics: Vec::new(),
            });
            self.milestones.last_mut().expect("just pushed")
        }
    }

    /// Look up a milestone record by `id`.
    pub fn milestone(&self, id: &str) -> Option<&MilestoneRecord> {
        self.milestones.iter().find(|m| m.id == id)
    }

    /// Mark a milestone as `InProgress`, increment its attempt counter, and record
    /// its pre-milestone `shadow.git` checkpoint commit.
    pub fn start_milestone(
        &mut self,
        id: &str,
        checkpoint_commit: Option<String>,
    ) -> Result<()> {
        let rec = self
            .milestones
            .iter_mut()
            .find(|m| m.id == id)
            .ok_or_else(|| anyhow::anyhow!("unknown milestone '{id}'"))?;
        rec.status = MilestoneStatus::InProgress;
        rec.attempts = rec.attempts.saturating_add(1);
        rec.last_failed_phase = None;
        rec.last_error = None;
        if checkpoint_commit.is_some() {
            rec.checkpoint_commit = checkpoint_commit;
        }
        self.current_milestone = Some(id.to_owned());
        self.last_failed_phase = None;
        self.last_error = None;
        Ok(())
    }

    /// Mark a milestone as `Completed`, clear `current_milestone` if it matches,
    /// and append a rolling summary to `completed_steps`.
    pub fn complete_milestone(
        &mut self,
        id: &str,
        summary: impl Into<String>,
    ) -> Result<()> {
        let rec = self
            .milestones
            .iter_mut()
            .find(|m| m.id == id)
            .ok_or_else(|| anyhow::anyhow!("unknown milestone '{id}'"))?;
        rec.status = MilestoneStatus::Completed;
        rec.last_error_hash = None;
        rec.last_failed_phase = None;
        rec.last_error = None;
        if self.current_milestone.as_deref() == Some(id) {
            self.current_milestone = None;
        }
        self.last_failed_phase = None;
        self.last_error = None;
        self.record_completed_step(summary);
        Ok(())
    }

    /// Mark a milestone as `Failed` (or `RolledBack`), record its `last_error_hash`,
    /// and append any new hash to `failed_hashes`.
    pub fn fail_milestone(
        &mut self,
        id: &str,
        error_hash: Option<String>,
        rolled_back: bool,
    ) -> Result<()> {
        let rec = self
            .milestones
            .iter_mut()
            .find(|m| m.id == id)
            .ok_or_else(|| anyhow::anyhow!("unknown milestone '{id}'"))?;
        rec.status = if rolled_back {
            MilestoneStatus::RolledBack
        } else {
            MilestoneStatus::Failed
        };
        rec.last_error_hash = error_hash.clone();
        if let Some(hash) = error_hash {
            self.record_failed_hash(hash);
        }
        if self.current_milestone.as_deref() == Some(id) {
            self.current_milestone = None;
        }
        Ok(())
    }

    /// Persist a terminal failure status along with the exact phase (`plan`,
    /// `build`, `checker`, `repair`, `judge`) and error summary so stopped runs
    /// never remain stuck in `status = "in_progress"`.
    pub fn record_phase_failure(
        &mut self,
        milestone_id: Option<&str>,
        phase: &str,
        error_summary: impl Into<String>,
        error_hash: Option<String>,
        rolled_back: bool,
    ) {
        let phase_clean = phase.trim().to_ascii_lowercase();
        let err_text = truncate_state_error(&error_summary.into(), 400);

        self.last_failed_phase = Some(phase_clean.clone());
        self.last_error = Some(err_text.clone());
        self.current_milestone = None;

        if let Some(hash) = error_hash.as_ref() {
            self.record_failed_hash(hash.clone());
        }

        if let Some(id) = milestone_id {
            if let Some(rec) = self.milestones.iter_mut().find(|m| m.id == id) {
                rec.status = if rolled_back {
                    MilestoneStatus::RolledBack
                } else {
                    MilestoneStatus::Failed
                };
                rec.last_failed_phase = Some(phase_clean);
                rec.last_error = Some(err_text);
                if error_hash.is_some() {
                    rec.last_error_hash = error_hash;
                }
            }
        }
    }

    /// Append a per-attempt repair diagnostic entry to the given milestone.
    pub fn record_repair_diagnostic(&mut self, milestone_id: &str, entry: RepairAttemptLog) {
        if let Some(rec) = self.milestones.iter_mut().find(|m| m.id == milestone_id) {
            rec.repair_diagnostics.push(entry);
        }
    }
}

fn truncate_state_error(raw: &str, max_chars: usize) -> String {
    let single_line = raw.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" | ");
    if single_line.chars().count() <= max_chars {
        single_line
    } else {
        let mut s: String = single_line.chars().take(max_chars).collect();
        s.push_str("...");
        s
    }
}

/// Paths created when bootstrapping `<project_root>/.sisu/`.
#[derive(Debug, Clone)]
pub struct SisuDirReport {
    pub spec_path: PathBuf,
    pub state_path: PathBuf,
    pub shards_dir: PathBuf,
}

/// Returns `true` if `<project_dir>/.sisu/spec.toml` already exists.
pub fn has_sisu_spec(project_dir: &Path) -> bool {
    project_dir
        .join(SISU_DIR_NAME)
        .join(SPEC_FILE_NAME)
        .is_file()
}

/// Load and parse `<project_dir>/.sisu/spec.toml`.
pub fn load_workspace_spec(project_dir: &Path) -> Result<WorkspaceSpec> {
    let spec_path = project_dir.join(SISU_DIR_NAME).join(SPEC_FILE_NAME);
    let raw = std::fs::read_to_string(&spec_path)
        .with_context(|| format!("failed to read {}", spec_path.display()))?;
    toml::from_str(&raw).with_context(|| format!("failed to parse {}", spec_path.display()))
}

/// Load and parse `<project_dir>/.sisu/state.toml`, returning an empty state if
/// the file does not yet exist.
pub fn load_workspace_state(project_dir: &Path) -> Result<WorkspaceState> {
    let state_path = project_dir.join(SISU_DIR_NAME).join(STATE_FILE_NAME);
    if !state_path.exists() {
        return Ok(WorkspaceState::default());
    }
    let raw = std::fs::read_to_string(&state_path)
        .with_context(|| format!("failed to read {}", state_path.display()))?;
    toml::from_str(&raw).with_context(|| format!("failed to parse {}", state_path.display()))
}

/// Write `<project_dir>/.sisu/spec.toml` from `spec` without touching `state.toml`.
pub fn write_workspace_spec(project_dir: &Path, spec: &SisuSpec) -> Result<PathBuf> {
    let workspace_spec = WorkspaceSpec::from_spec(spec);
    write_workspace_spec_record(project_dir, &workspace_spec)
}

/// Persist an already-constructed [`WorkspaceSpec`] to `<project_dir>/.sisu/spec.toml`.
pub fn write_workspace_spec_record(
    project_dir: &Path,
    workspace_spec: &WorkspaceSpec,
) -> Result<PathBuf> {
    let sisu_dir = project_dir.join(SISU_DIR_NAME);
    std::fs::create_dir_all(&sisu_dir)
        .with_context(|| format!("failed to create {}", sisu_dir.display()))?;

    let spec_toml =
        toml::to_string_pretty(workspace_spec).context("failed to serialize .sisu/spec.toml")?;
    let spec_path = sisu_dir.join(SPEC_FILE_NAME);
    crate::atomic_file::write_atomic(&spec_path, spec_toml.as_bytes(), false)?;
    Ok(spec_path)
}

/// Persist `state` to `<project_dir>/.sisu/state.toml`.
pub fn save_workspace_state(project_dir: &Path, state: &WorkspaceState) -> Result<PathBuf> {
    let sisu_dir = project_dir.join(SISU_DIR_NAME);
    std::fs::create_dir_all(&sisu_dir)
        .with_context(|| format!("failed to create {}", sisu_dir.display()))?;

    let state_toml =
        toml::to_string_pretty(state).context("failed to serialize .sisu/state.toml")?;
    let state_path = sisu_dir.join(STATE_FILE_NAME);
    crate::atomic_file::write_atomic(&state_path, state_toml.as_bytes(), false)?;
    Ok(state_path)
}

/// Create `<project_dir>/.sisu/`, `.sisu/shards/`, and write typed `spec.toml` and `state.toml`.
/// Preserves an existing `state.toml` if one is already present.
pub fn init_sisu_dir(project_dir: &Path, spec: &SisuSpec) -> Result<SisuDirReport> {
    init_sisu_dir_record(project_dir, &WorkspaceSpec::from_spec(spec))
}

pub(crate) fn init_sisu_dir_record(
    project_dir: &Path,
    spec: &WorkspaceSpec,
) -> Result<SisuDirReport> {
    let spec_path = write_workspace_spec_record(project_dir, spec)?;
    let sisu_dir = project_dir.join(SISU_DIR_NAME);
    let state_path = sisu_dir.join(STATE_FILE_NAME);
    let shards_dir = sisu_dir.join(SHARDS_DIR_NAME);

    if !state_path.exists() {
        save_workspace_state(project_dir, &WorkspaceState::default())?;
    }

    std::fs::create_dir_all(&shards_dir)
        .with_context(|| format!("failed to create {}", shards_dir.display()))?;

    Ok(SisuDirReport {
        spec_path,
        state_path,
        shards_dir,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sisu_specs::{
        ApiProvider, LanguageConfig, ModeConfig, ModelConfig, ModelSource, ProjectLocation,
    };

    #[test]
    fn writes_parseable_spec_and_state_toml_without_leaking_secrets() {
        let root =
            std::env::temp_dir().join(format!("sisu-workspace-state-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let project_dir = root.join("demo");
        std::fs::create_dir_all(&project_dir).unwrap();

        let secret = "sk-super-secret-never-write-me";
        let spec = SisuSpec::new(
            ProjectLocation::new(&root, "demo").unwrap(),
            ModelConfig::new(
                ModelSource::Api {
                    provider: ApiProvider::Anthropic,
                    api_key: Some(secret.to_owned()),
                    base_url: None,
                },
                "claude-sonnet-4-6",
            )
            .unwrap(),
            LanguageConfig::new(Language::Python),
            ModeConfig::new(ExecutionMode::Build, "build a parser").unwrap(),
        );

        let report = init_sisu_dir(&project_dir, &spec).unwrap();
        let raw_spec = std::fs::read_to_string(&report.spec_path).unwrap();
        let raw_state = std::fs::read_to_string(&report.state_path).unwrap();

        assert!(!raw_spec.contains(secret));
        assert!(!raw_state.contains(secret));

        let parsed_spec: WorkspaceSpec = toml::from_str(&raw_spec).unwrap();
        assert_eq!(parsed_spec.goal, "build a parser");
        assert_eq!(parsed_spec.language, Language::Python);
        assert_eq!(parsed_spec.mode, ExecutionMode::Build);
        assert_eq!(parsed_spec.model_source, "api:anthropic");
        assert_eq!(parsed_spec.model_name, "claude-sonnet-4-6");
        assert_eq!(parsed_spec.verify_cmd, "pytest -q");
        assert_eq!(parsed_spec.locked_paths, vec!["tests/", ".sisu/"]);

        let parsed_state: WorkspaceState = toml::from_str(&raw_state).unwrap();
        assert!(parsed_state.completed_steps.is_empty());
        assert!(parsed_state.failed_hashes.is_empty());
        assert!(report.shards_dir.is_dir());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn persists_framework_and_normalized_version_in_spec_toml() {
        let root = std::env::temp_dir().join(format!(
            "sisu-workspace-framework-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let project_dir = root.join("pydantic-app");
        std::fs::create_dir_all(&project_dir).unwrap();

        let fw = FrameworkSpec::new("pydantic", "2.14.4").unwrap();
        let spec = SisuSpec::new(
            ProjectLocation::new(&root, "pydantic-app").unwrap(),
            ModelConfig::new(
                ModelSource::Api {
                    provider: ApiProvider::OpenAI,
                    api_key: None,
                    base_url: None,
                },
                "gpt-4o-mini",
            )
            .unwrap(),
            LanguageConfig::new(Language::Python).with_framework(fw),
            ModeConfig::new(ExecutionMode::Build, "validate payloads").unwrap(),
        );

        let report = init_sisu_dir(&project_dir, &spec).unwrap();
        let parsed = load_workspace_spec(&project_dir).unwrap();
        assert_eq!(parsed.framework.as_deref(), Some("pydantic"));
        assert_eq!(parsed.framework_version.as_deref(), Some("2.14"));
        assert_eq!(parsed.shard_id.as_deref(), Some("python_pydantic_2_14"));
        assert!(report.shards_dir.is_dir());

        let restored_fw = parsed.framework_spec().unwrap().unwrap();
        assert_eq!(restored_fw.name, "pydantic");
        assert_eq!(restored_fw.version, "2.14");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tracks_verify_cmds_and_milestone_lifecycle_in_state_toml() {
        let root = std::env::temp_dir().join(format!(
            "sisu-workspace-milestones-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let project_dir = root.join("py-service");
        std::fs::create_dir_all(&project_dir).unwrap();

        let lang = LanguageConfig::new(Language::Python)
            .with_verify_commands(vec!["pyright".to_owned(), "pytest -q".to_owned()]);
        let spec = SisuSpec::new(
            ProjectLocation::new(&root, "py-service").unwrap(),
            ModelConfig::new(
                ModelSource::Local {
                    provider: crate::sisu_specs::LocalProvider::Ollama,
                    base_url: None,
                },
                "qwen2.5-coder:7b",
            )
            .unwrap(),
            lang,
            ModeConfig::new(ExecutionMode::Build, "implement schema models").unwrap(),
        );
        init_sisu_dir(&project_dir, &spec).unwrap();

        let parsed_spec = load_workspace_spec(&project_dir).unwrap();
        assert_eq!(parsed_spec.verify_cmd, "pyright");
        assert_eq!(parsed_spec.verify_cmds, vec!["pyright", "pytest -q"]);
        assert_eq!(
            parsed_spec.effective_verify_cmds(),
            vec!["pyright", "pytest -q"]
        );

        // Legacy spec.toml without verify_cmds still falls back cleanly.
        let legacy_raw = r#"
goal = "legacy"
language = "python"
mode = "build"
model_source = "local:ollama"
model_name = "qwen2.5-coder:7b"
verify_cmd = "pytest -q"
locked_paths = ["tests/", ".sisu/"]
"#;
        let legacy: WorkspaceSpec = toml::from_str(legacy_raw).unwrap();
        assert_eq!(legacy.effective_verify_cmds(), vec!["pytest -q"]);

        // Exercise milestone tracking + 5-step rolling cap.
        let mut state = load_workspace_state(&project_dir).unwrap();
        state.upsert_milestone("m1", "Define request models");
        state.upsert_milestone("m2", "Add validators");
        state
            .start_milestone("m1", Some("abc1234".to_owned()))
            .unwrap();
        assert_eq!(state.current_milestone.as_deref(), Some("m1"));
        assert_eq!(state.milestone("m1").unwrap().attempts, 1);
        assert_eq!(
            state.milestone("m1").unwrap().status,
            MilestoneStatus::InProgress
        );

        state
            .fail_milestone("m1", Some("errhash1".to_owned()), true)
            .unwrap();
        assert_eq!(state.current_milestone, None);
        assert_eq!(
            state.milestone("m1").unwrap().status,
            MilestoneStatus::RolledBack
        );
        assert_eq!(state.failed_hashes, vec!["errhash1"]);
        assert!(!state.record_failed_hash("errhash1")); // duplicate ignored

        state
            .start_milestone("m1", Some("def5678".to_owned()))
            .unwrap();
        assert_eq!(state.milestone("m1").unwrap().attempts, 2);
        state
            .complete_milestone("m1", "m1: models passing pyright + pytest")
            .unwrap();
        assert_eq!(
            state.milestone("m1").unwrap().status,
            MilestoneStatus::Completed
        );

        for i in 2..=7 {
            state.record_completed_step(format!("step {i}"));
        }
        assert_eq!(state.completed_steps.len(), MAX_COMPLETED_STEPS);
        assert_eq!(state.completed_steps[0], "step 3");
        assert_eq!(state.completed_steps[4], "step 7");

        save_workspace_state(&project_dir, &state).unwrap();
        let reloaded = load_workspace_state(&project_dir).unwrap();
        assert_eq!(reloaded, state);

        let _ = std::fs::remove_dir_all(&root);
    }
}
