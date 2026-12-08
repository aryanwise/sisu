use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::sisu_specs::language_config::Language;
use crate::sisu_specs::mode_config::ExecutionMode;
use crate::sisu_specs::SisuSpec;

pub const SISU_DIR_NAME: &str = ".sisu";
pub const SPEC_FILE_NAME: &str = "spec.toml";
pub const STATE_FILE_NAME: &str = "state.toml";

/// Read-only execution anchor stored at `<project_root>/.sisu/spec.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSpec {
    pub goal: String,
    pub language: Language,
    pub mode: ExecutionMode,
    pub model_source: String,
    pub model_name: String,
    pub verify_cmd: String,
    pub locked_paths: Vec<String>,
}

impl WorkspaceSpec {
    pub fn from_spec(spec: &SisuSpec) -> Self {
        Self {
            goal: spec.mode.user_prompt.clone(),
            language: spec.language.language,
            mode: spec.mode.mode,
            model_source: spec.model.source.spec_label(),
            model_name: spec.model.model_name.clone(),
            verify_cmd: spec.language.verify_command().to_owned(),
            locked_paths: vec!["tests/".to_owned(), ".sisu/".to_owned()],
        }
    }
}

/// Rolling JIT execution state stored at `<project_root>/.sisu/state.toml`.
///
/// `completed_steps` is capped at the last 5 one-line summaries during execution.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceState {
    pub completed_steps: Vec<String>,
    pub failed_hashes: Vec<String>,
}

/// Paths created when bootstrapping `<project_root>/.sisu/`.
#[derive(Debug, Clone)]
pub struct SisuDirReport {
    pub spec_path: PathBuf,
    pub state_path: PathBuf,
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
    let sisu_dir = project_dir.join(SISU_DIR_NAME);
    std::fs::create_dir_all(&sisu_dir)
        .with_context(|| format!("failed to create {}", sisu_dir.display()))?;

    let workspace_spec = WorkspaceSpec::from_spec(spec);
    let spec_toml =
        toml::to_string_pretty(&workspace_spec).context("failed to serialize .sisu/spec.toml")?;
    let spec_path = sisu_dir.join(SPEC_FILE_NAME);
    std::fs::write(&spec_path, spec_toml)
        .with_context(|| format!("failed to write {}", spec_path.display()))?;
    Ok(spec_path)
}

/// Create `<project_dir>/.sisu/` and write typed `spec.toml` and `state.toml`.
/// Preserves an existing `state.toml` if one is already present.
pub fn init_sisu_dir(project_dir: &Path, spec: &SisuSpec) -> Result<SisuDirReport> {
    let spec_path = write_workspace_spec(project_dir, spec)?;
    let state_path = project_dir.join(SISU_DIR_NAME).join(STATE_FILE_NAME);

    if !state_path.exists() {
        let workspace_state = WorkspaceState::default();
        let state_toml = toml::to_string_pretty(&workspace_state)
            .context("failed to serialize .sisu/state.toml")?;
        std::fs::write(&state_path, state_toml)
            .with_context(|| format!("failed to write {}", state_path.display()))?;
    }

    Ok(SisuDirReport {
        spec_path,
        state_path,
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

        let _ = std::fs::remove_dir_all(&root);
    }
}
