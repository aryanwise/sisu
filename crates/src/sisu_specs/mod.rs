pub mod language_config;
pub mod location;
pub mod mode_config;
pub mod models_config;
pub mod prompts;
pub mod shadow_git;
pub mod workspace_state;

use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{bail, Result};
use rig::Agent;

pub use language_config::{EnvInspection, Language, LanguageConfig};
pub use location::ProjectLocation;
pub use mode_config::{ExecutionMode, ModeConfig};
pub use models_config::{ApiProvider, LocalProvider, ModelConfig, ModelSource};
pub use prompts::build_system_prompt;
pub use shadow_git::ShadowGit;
pub use workspace_state::WorkspaceState;

/// Optional overrides applied when loading an existing workspace.
#[derive(Debug, Default, Clone)]
pub struct LoadOverrides {
    pub model: Option<ModelConfig>,
    pub api_key: Option<String>,
    pub language: Option<Language>,
    pub mode: Option<ExecutionMode>,
    pub user_prompt: Option<String>,
    pub temperature: Option<f64>,
    pub max_tokens: Option<u64>,
}

/// Whether a loaded workspace already belonged to Sisu or was attached from an
/// existing user project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceOrigin {
    /// Existing Sisu workspace resumed from `.sisu/spec.toml` and `.sisu/state.toml`.
    ExistingSisu,
    /// Pre-existing project attached to Sisu (`.sisu/` and `shadow.git` bootstrapped
    /// while preserving existing manifests, dependencies, and user `.git`).
    AttachedExisting,
}

impl fmt::Display for WorkspaceOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ExistingSisu => write!(f, "Resumed existing Sisu project"),
            Self::AttachedExisting => write!(f, "Attached existing project to Sisu"),
        }
    }
}

/// Complete workspace loaded from an existing project directory on disk.
#[derive(Debug, Clone)]
pub struct LoadedWorkspace {
    pub origin: WorkspaceOrigin,
    pub spec: SisuSpec,
    pub state: WorkspaceState,
    pub env: EnvInspection,
    pub gitignore_path: PathBuf,
    pub spec_path: PathBuf,
    pub state_path: PathBuf,
    pub shadow_git_dir: PathBuf,
    pub shadow_head: String,
    pub steps: Vec<String>,
}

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
        lang_report.executed_steps.push(format!(
            "Ensure minimal .gitignore -> {}",
            gitignore_path.display()
        ));

        let sisu_dir = workspace_state::init_sisu_dir(&project_dir, self)?;
        lang_report.executed_steps.push(format!(
            "Write Sisu workspace files -> {}, {}",
            sisu_dir.spec_path.display(),
            sisu_dir.state_path.display()
        ));

        let shadow_git = ShadowGit::new(&project_dir);
        let (baseline_commit, newly_created) = shadow_git.ensure_initialized()?;
        let shadow_step = if newly_created {
            format!(
                "Initialize shadow.git baseline ({baseline_commit}) -> {}",
                shadow_git.git_dir().display()
            )
        } else {
            format!(
                "Reuse existing shadow.git history ({baseline_commit}) -> {}",
                shadow_git.git_dir().display()
            )
        };
        lang_report.executed_steps.push(shadow_step);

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

    /// Load an already-created project from `project_dir`, reusing its existing
    /// manifests, dependencies, isolated environment, `.sisu/state.toml`, and
    /// `.sisu/shadow.git` history.
    ///
    /// - If `<project_dir>/.sisu/spec.toml` exists, resumes the Sisu workspace
    ///   (applying any explicit `overrides` while preserving `state.toml`).
    /// - If `<project_dir>` is an existing non-Sisu project, detects its language
    ///   and dependencies, preserves existing manifests/env, and attaches `.sisu/`
    ///   + `shadow.git` cleanly.
    pub fn load_workspace(
        project_dir: impl AsRef<Path>,
        overrides: LoadOverrides,
    ) -> Result<LoadedWorkspace> {
        let location = ProjectLocation::from_existing_dir(project_dir)?;
        let resolved_dir = location.project_path();

        if workspace_state::has_sisu_spec(&resolved_dir) {
            load_existing_sisu_workspace(location, overrides)
        } else {
            attach_existing_project(location, overrides)
        }
    }
}

fn load_existing_sisu_workspace(
    location: ProjectLocation,
    overrides: LoadOverrides,
) -> Result<LoadedWorkspace> {
    let project_dir = location.project_path();
    let saved_spec = workspace_state::load_workspace_spec(&project_dir)?;
    let state = workspace_state::load_workspace_state(&project_dir)?;

    let language_choice = overrides.language.unwrap_or(saved_spec.language);
    let language = LanguageConfig::new(language_choice);

    let mode_choice = overrides.mode.unwrap_or(saved_spec.mode);
    let prompt_text = overrides
        .user_prompt
        .clone()
        .unwrap_or_else(|| saved_spec.goal.clone());
    let mode = ModeConfig::new(mode_choice, prompt_text)?;

    let mut model = match overrides.model.clone() {
        Some(m) => m,
        None => {
            let mut source = ModelSource::from_spec_label(&saved_spec.model_source)?;
            if let (ModelSource::Api { api_key, .. }, Some(key)) =
                (&mut source, overrides.api_key.clone())
            {
                *api_key = Some(key);
            }
            ModelConfig::new(source, &saved_spec.model_name)?
        }
    };
    if overrides.temperature.is_some() {
        model = model.with_temperature(overrides.temperature);
    }
    if overrides.max_tokens.is_some() {
        model = model.with_max_tokens(overrides.max_tokens);
    }

    let spec = SisuSpec::new(location, model, language, mode);
    let mut steps = Vec::new();

    // Reuse existing manifests & dependencies; only bootstrap missing isolated env pieces.
    let lang_report = spec.language.initialize_project(&project_dir)?;
    steps.extend(lang_report.executed_steps);

    let gitignore_path = location::ensure_minimal_gitignore(&project_dir)?;
    steps.push(format!(
        "Verify minimal .gitignore -> {}",
        gitignore_path.display()
    ));

    let spec_changed = overrides.model.is_some()
        || overrides.language.is_some()
        || overrides.mode.is_some()
        || overrides.user_prompt.is_some();
    let sisu_dir = project_dir.join(workspace_state::SISU_DIR_NAME);
    let spec_path = if spec_changed {
        let p = workspace_state::write_workspace_spec(&project_dir, &spec)?;
        steps.push(format!(
            "Updated .sisu/spec.toml with CLI overrides (state.toml preserved) -> {}",
            p.display()
        ));
        p
    } else {
        let p = sisu_dir.join(workspace_state::SPEC_FILE_NAME);
        steps.push(format!(
            "Loaded existing .sisu/spec.toml -> {}",
            p.display()
        ));
        p
    };
    let state_path = sisu_dir.join(workspace_state::STATE_FILE_NAME);
    if !state_path.exists() {
        let _ = workspace_state::init_sisu_dir(&project_dir, &spec)?;
    }

    let shadow_git = ShadowGit::new(&project_dir);
    let (shadow_head, newly_created) = shadow_git.ensure_initialized()?;
    steps.push(if newly_created {
        format!(
            "Initialized missing shadow.git baseline ({shadow_head}) -> {}",
            shadow_git.git_dir().display()
        )
    } else {
        format!(
            "Reused existing shadow.git history ({shadow_head}) -> {}",
            shadow_git.git_dir().display()
        )
    });

    let env = spec.language.inspect_existing(&project_dir);

    Ok(LoadedWorkspace {
        origin: WorkspaceOrigin::ExistingSisu,
        spec,
        state,
        env,
        gitignore_path,
        spec_path,
        state_path,
        shadow_git_dir: shadow_git.git_dir().to_path_buf(),
        shadow_head,
        steps,
    })
}

fn attach_existing_project(
    location: ProjectLocation,
    overrides: LoadOverrides,
) -> Result<LoadedWorkspace> {
    let project_dir = location.project_path();
    let language_choice = match overrides
        .language
        .or_else(|| language_config::detect_language(&project_dir))
    {
        Some(lang) => lang,
        None => bail!(
            "could not auto-detect project language in {} (pass --language python|typescript|rust)",
            project_dir.display()
        ),
    };
    let language = LanguageConfig::new(language_choice);

    let prompt_text = match overrides.user_prompt {
        Some(p) => p,
        None => bail!(
            "existing project at {} has no .sisu/spec.toml yet; pass --prompt to attach it to Sisu",
            project_dir.display()
        ),
    };
    let mode = ModeConfig::new(overrides.mode.unwrap_or_default(), prompt_text)?;

    let mut model = match overrides.model {
        Some(m) => m,
        None => ModelConfig::new(
            ModelSource::Local {
                provider: LocalProvider::Ollama,
                base_url: None,
            },
            LocalProvider::Ollama.default_model(),
        )?,
    };
    if overrides.temperature.is_some() {
        model = model.with_temperature(overrides.temperature);
    }
    if overrides.max_tokens.is_some() {
        model = model.with_max_tokens(overrides.max_tokens);
    }

    let spec = SisuSpec::new(location, model, language, mode);
    let init_report = spec.initialize_workspace()?;
    let state = workspace_state::load_workspace_state(&project_dir)?;
    let env = spec.language.inspect_existing(&project_dir);

    Ok(LoadedWorkspace {
        origin: WorkspaceOrigin::AttachedExisting,
        spec,
        state,
        env,
        gitignore_path: init_report.gitignore_path,
        spec_path: init_report.spec_path,
        state_path: init_report.state_path,
        shadow_git_dir: init_report.shadow_git_dir,
        shadow_head: init_report.baseline_commit,
        steps: init_report.executed_steps,
    })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_existing_sisu_project_and_preserves_state_deps_and_shadow_git() {
        let base = std::env::temp_dir().join(format!("sisu-load-existing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let project_dir = base.join("existing-rs");
        std::fs::create_dir_all(project_dir.join("src")).unwrap();

        let original_cargo_toml =
            "[package]\nname = \"existing-rs\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nserde = \"1\"\n";
        std::fs::write(project_dir.join("Cargo.toml"), original_cargo_toml).unwrap();
        std::fs::write(project_dir.join("src/main.rs"), "fn main() {}\n").unwrap();

        let initial_spec = SisuSpec::new(
            ProjectLocation::new(&base, "existing-rs").unwrap(),
            ModelConfig::new(
                ModelSource::Local {
                    provider: LocalProvider::Ollama,
                    base_url: None,
                },
                "qwen2.5-coder:7b",
            )
            .unwrap(),
            LanguageConfig::new(Language::Rust),
            ModeConfig::new(ExecutionMode::Build, "add json output").unwrap(),
        );
        let init_report = initial_spec.initialize_workspace().unwrap();

        // Simulate prior execution state in .sisu/state.toml.
        let saved_state = WorkspaceState {
            completed_steps: vec!["step 1: added serde derive".to_owned()],
            failed_hashes: vec!["deadbeef".to_owned()],
        };
        std::fs::write(
            &init_report.state_path,
            toml::to_string_pretty(&saved_state).unwrap(),
        )
        .unwrap();

        let loaded = SisuSpec::load_workspace(&project_dir, LoadOverrides::default()).unwrap();
        assert_eq!(loaded.origin, WorkspaceOrigin::ExistingSisu);
        assert_eq!(loaded.spec.mode.user_prompt, "add json output");
        assert_eq!(loaded.spec.language.language, Language::Rust);
        assert_eq!(loaded.spec.model.model_name, "qwen2.5-coder:7b");
        assert_eq!(loaded.state, saved_state);
        assert_eq!(loaded.shadow_head, init_report.baseline_commit);
        assert!(loaded.env.has_manifest);
        assert_eq!(loaded.env.detected_dep_files, vec!["Cargo.toml"]);
        assert_eq!(
            std::fs::read_to_string(project_dir.join("Cargo.toml")).unwrap(),
            original_cargo_toml
        );
        assert!(!project_dir.join(".git").exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn attaches_existing_non_sisu_project_without_touching_deps_or_gitignore_entries() {
        let base =
            std::env::temp_dir().join(format!("sisu-attach-existing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let project_dir = base.join("user-ts-app");
        std::fs::create_dir_all(project_dir.join("node_modules/chalk")).unwrap();
        std::fs::write(
            project_dir.join("package.json"),
            r#"{"name":"user-ts-app","dependencies":{"chalk":"^5.0.0"}}"#,
        )
        .unwrap();
        std::fs::write(project_dir.join("tsconfig.json"), "{}").unwrap();
        std::fs::write(project_dir.join(".gitignore"), "dist/\n").unwrap();

        let loaded = SisuSpec::load_workspace(
            &project_dir,
            LoadOverrides {
                user_prompt: Some("add cli flags".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(loaded.origin, WorkspaceOrigin::AttachedExisting);
        assert_eq!(loaded.spec.language.language, Language::TypeScript);
        assert!(loaded.env.has_manifest);
        assert!(loaded.env.has_isolated_env);
        assert!(loaded
            .env
            .detected_dep_files
            .contains(&"package.json".to_owned()));
        assert!(loaded
            .env
            .detected_dep_files
            .contains(&"tsconfig.json".to_owned()));
        assert!(project_dir.join("node_modules/chalk").is_dir());
        assert_eq!(
            std::fs::read_to_string(project_dir.join(".gitignore")).unwrap(),
            "dist/\n.venv/\n.sisu/\n"
        );
        assert!(project_dir.join(".sisu/spec.toml").is_file());
        assert!(project_dir.join(".sisu/state.toml").is_file());
        assert!(project_dir.join(".sisu/shadow.git/HEAD").is_file());
        assert!(!project_dir.join(".git").exists());

        let _ = std::fs::remove_dir_all(&base);
    }
}
