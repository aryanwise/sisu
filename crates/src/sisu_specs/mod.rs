pub mod language_config;
pub mod location;
pub mod mode_config;
pub mod models_config;
pub mod prompts;
pub mod shadow_git;
pub mod workspace_state;

use std::fmt;
use std::path::PathBuf;

use anyhow::Result;
use rig::Agent;

pub use language_config::{Language, LanguageConfig};
pub use location::ProjectLocation;
pub use mode_config::{ExecutionMode, ModeConfig};
pub use models_config::{ApiProvider, LocalProvider, ModelConfig, ModelSource};
pub use prompts::build_system_prompt;
pub use shadow_git::ShadowGit;

/// Complete summary of workspace initialization steps and bootstrapped paths.
#[derive(Debug, Clone)]
pub struct WorkspaceInitReport {
    pub project_dir: PathBuf,
    pub isolated_env_dir: PathBuf,
    pub gitignore_path: PathBuf,
    pub spec_path: PathBuf,
    pub state_path: PathBuf,
    pub shadow_git_dir: PathBuf,
    pub baseline_commit: String,
    pub executed_steps: Vec<String>,
}

/// Aggregated specification produced from user inputs and passed to `sisu_execution`.
#[derive(Debug, Clone)]
pub struct SisuSpec {
    pub location: ProjectLocation,
    pub model: ModelConfig,
    pub language: LanguageConfig,
    pub mode: ModeConfig,
    pub system_prompt: String,
}

impl SisuSpec {
    pub fn new(
        location: ProjectLocation,
        model: ModelConfig,
        language: LanguageConfig,
        mode: ModeConfig,
    ) -> Self {
        let system_prompt = build_system_prompt(mode.mode, language.language);
        Self {
            location,
            model,
            language,
            mode,
            system_prompt,
        }
    }

    /// Instantiate the configured `rig::Agent` with this spec's system prompt.
    pub fn build_agent(&self) -> Result<Agent> {
        self.model.build_agent(&self.system_prompt)
    }

    /// Bootstrap the target workspace in strict order:
    /// 1. Ensure project directory exists
    /// 2. Run language/isolated-env initialization (`cargo`, `pytest`/`.venv`, or `npm`)
    /// 3. Ensure minimal `.gitignore` (`.venv/` and `.sisu/`)
    /// 4. Write `.sisu/spec.toml` and `.sisu/state.toml`
    /// 5. Initialize isolated `.sisu/shadow.git` and create `"sisu: baseline"` commit
    pub fn initialize_workspace(&self) -> Result<WorkspaceInitReport> {
        let project_dir = self.location.ensure_exists()?;
        let mut lang_report = self.language.initialize_project(&project_dir)?;

        let gitignore_path = location::ensure_minimal_gitignore(&project_dir)?;
        lang_report
            .executed_steps
            .push(format!("Ensure minimal .gitignore -> {}", gitignore_path.display()));

        let sisu_dir = workspace_state::init_sisu_dir(&project_dir, self)?;
        lang_report.executed_steps.push(format!(
            "Write Sisu workspace files -> {}, {}",
            sisu_dir.spec_path.display(),
            sisu_dir.state_path.display()
        ));

        let shadow_git = ShadowGit::new(&project_dir);
        let baseline_commit = shadow_git.init_baseline()?;
        lang_report.executed_steps.push(format!(
            "Initialize shadow.git baseline ({baseline_commit}) -> {}",
            shadow_git.git_dir().display()
        ));

        Ok(WorkspaceInitReport {
            project_dir: lang_report.project_dir,
            isolated_env_dir: lang_report.isolated_env_dir,
            gitignore_path,
            spec_path: sisu_dir.spec_path,
            state_path: sisu_dir.state_path,
            shadow_git_dir: shadow_git.git_dir().to_path_buf(),
            baseline_commit,
            executed_steps: lang_report.executed_steps,
        })
    }
}

impl fmt::Display for SisuSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let project_dir = self.location.project_path();
        let init_steps = self.language.init_steps(&project_dir);
        let env_vars = self.language.env_vars(&project_dir);

        writeln!(f, "================ SISU SPEC ================")?;
        writeln!(f, "Location      : {}", self.location)?;
        writeln!(f, "Model         : {}", self.model)?;
        writeln!(f, "Language      : {}", self.language)?;
        writeln!(
            f,
            "Isolated Env  : {}",
            self.language.isolated_env_path(&project_dir).display()
        )?;
        writeln!(f, "Mode          : {}", self.mode.mode)?;
        writeln!(f, "User Prompt   : {}", self.mode.user_prompt)?;

        writeln!(f, "\nInit Steps:")?;
        for (idx, step) in init_steps.iter().enumerate() {
            writeln!(f, "  {}. {step}", idx + 1)?;
        }

        writeln!(f, "\nIsolated Env Vars:")?;
        for (key, value) in &env_vars {
            let preview = if key == "PATH" && value.chars().count() > 80 {
                let truncated: String = value.chars().take(80).collect();
                format!("{truncated}...")
            } else {
                value.clone()
            };
            writeln!(f, "  {key}={preview}")?;
        }

        writeln!(f, "\nSystem Prompt:\n{}", self.system_prompt)?;
        write!(f, "===========================================")
    }
}
