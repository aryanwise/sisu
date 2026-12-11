pub mod language_config;
pub mod location;
pub mod mode_config;
pub mod models_config;
pub mod prompts;
pub mod shadow_git;
pub mod shards;
pub mod sisu_home;
pub mod workspace_state;

use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use rig::Agent;

pub use language_config::{
    DetectedDependency, EnvInspection, Language, LanguageConfig, detect_dependencies,
};
pub use location::ProjectLocation;
pub use mode_config::{ExecutionMode, ModeConfig};
pub use models_config::{
    ApiProvider, DEFAULT_OLLAMA_NUM_CTX, LocalProvider, ModelConfig, ModelSource,
};
pub use prompts::{
    BASE_JUDGE_SYSTEM_PROMPT, FILE_BLOCK_END, FILE_BLOCK_START_PREFIX, FILE_BLOCK_SUFFIX,
    ModelPromptProfile, PromptProfileRegistry, PromptTier, build_judge_system_prompt,
    build_system_prompt, build_system_prompt_for_profile, build_system_prompt_with_framework,
};
pub use shadow_git::{ShadowDiff, ShadowGit};
pub use shards::{
    AvailableShard, DependencyShardStatus, FrameworkSpec, ShardMatchOutcome, ShardUnpackStatus,
    normalize_shard_id,
};
pub use sisu_home::{
    CredentialSource, CredentialsStore, GlobalConfig, ProviderAuthStatus, ResolvedCredential,
    SisuHome, SisuHomeInitReport,
};
pub use workspace_state::{
    MilestoneRecord, MilestoneStatus, RepairAttemptLog, WorkspaceSpec, WorkspaceState,
};

/// Optional overrides applied when loading an existing workspace.
#[derive(Debug, Default, Clone)]
pub struct LoadOverrides {
    pub model: Option<ModelConfig>,
    pub api_key: Option<String>,
    pub language: Option<Language>,
    pub framework: Option<FrameworkSpec>,
    pub shards_dir: Option<PathBuf>,
    pub mode: Option<ExecutionMode>,
    pub user_prompt: Option<String>,
    pub verify_cmds: Option<Vec<String>>,
    pub temperature: Option<f64>,
    pub max_tokens: Option<u64>,
    pub num_ctx: Option<u32>,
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
    pub sisu_home_dir: PathBuf,
    pub gitignore_path: PathBuf,
    pub spec_path: PathBuf,
    pub state_path: PathBuf,
    pub shards_dir: PathBuf,
    pub shard_status: ShardUnpackStatus,
    pub active_shard_ids: Vec<String>,
    pub dependency_matches: Vec<DependencyShardStatus>,
    pub unpacked_shards: Vec<ShardUnpackStatus>,
    pub shadow_git_dir: PathBuf,
    pub shadow_head: String,
    pub shadow_clean: bool,
    pub steps: Vec<String>,
}

/// Complete summary of workspace initialization steps and bootstrapped paths.
#[derive(Debug, Clone)]
pub struct WorkspaceInitReport {
    pub sisu_home_dir: PathBuf,
    pub project_dir: PathBuf,
    pub isolated_env_dir: PathBuf,
    pub gitignore_path: PathBuf,
    pub spec_path: PathBuf,
    pub state_path: PathBuf,
    pub shards_dir: PathBuf,
    pub shard_status: ShardUnpackStatus,
    pub active_shard_ids: Vec<String>,
    pub dependency_matches: Vec<DependencyShardStatus>,
    pub unpacked_shards: Vec<ShardUnpackStatus>,
    pub shadow_git_dir: PathBuf,
    pub baseline_commit: String,
    pub baseline_clean: bool,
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
        let profile = ModelPromptProfile::from_model_config(&model);
        let system_prompt = build_system_prompt_for_profile(
            mode.mode,
            language.language,
            language.framework.as_ref(),
            &profile,
        );
        Self {
            location,
            model,
            language,
            mode,
            system_prompt,
        }
    }

    /// Instantiate the configured `rig::Agent` with this spec's system prompt,
    /// loading API credentials from inline override, env vars, or global
    /// `~/.sisu/credentials.toml`.
    #[allow(dead_code)]
    pub fn build_agent(&self) -> Result<Agent> {
        self.model.build_agent(&self.system_prompt)
    }

    /// Instantiate the configured `rig::Agent` using an explicit [`SisuHome`].
    pub fn build_agent_with_home(&self, home: &SisuHome) -> Result<Agent> {
        self.model.build_agent_with_home(&self.system_prompt, home)
    }

    /// Bootstrap the target workspace using the default global [`SisuHome`]
    /// (`$SISU_HOME` or `~/.sisu`).
    #[allow(dead_code)]
    pub fn initialize_workspace(&self) -> Result<WorkspaceInitReport> {
        let home = SisuHome::resolve()?;
        self.initialize_workspace_with_home(&home, None)
    }

    /// Bootstrap the target workspace in strict order:
    /// 1. Ensure global Sisu home (`~/.sisu/` or `$SISU_HOME/`) is initialized
    /// 2. Ensure project directory exists
    /// 3. Run language/isolated-env initialization (`cargo`, `pytest`/`.venv`, or `npm`)
    /// 4. Ensure minimal `.gitignore` (`.venv/` and `.sisu/`)
    /// 5. Write `.sisu/spec.toml`, `.sisu/state.toml`, and create `.sisu/shards/`
    /// 6. Unpack ONLY the needed framework shard into `.sisu/shards/`
    /// 7. Initialize isolated `.sisu/shadow.git` and take a clean `"sisu: baseline"` snapshot
    pub fn initialize_workspace_with_home(
        &self,
        home: &SisuHome,
        extra_shards_dir: Option<&Path>,
    ) -> Result<WorkspaceInitReport> {
        Self::initialize_workspace_record(
            &self.location,
            &self.language,
            &WorkspaceSpec::from_spec(self),
            home,
            extra_shards_dir,
        )
    }

    /// Bootstrap a workspace before the user has entered their first task.
    /// The caller can leave model selection empty until the first run.
    pub fn initialize_workspace_without_goal(
        location: &ProjectLocation,
        language: &LanguageConfig,
        model: Option<&ModelConfig>,
        home: &SisuHome,
        extra_shards_dir: Option<&Path>,
    ) -> Result<WorkspaceInitReport> {
        let mut workspace_spec = WorkspaceSpec::for_language(language);
        if let Some(model) = model {
            workspace_spec.model_source = model.source.spec_label();
            workspace_spec.model_name.clone_from(&model.model_name);
        }
        Self::initialize_workspace_record(
            location,
            language,
            &workspace_spec,
            home,
            extra_shards_dir,
        )
    }

    fn initialize_workspace_record(
        location: &ProjectLocation,
        language: &LanguageConfig,
        workspace_spec: &WorkspaceSpec,
        home: &SisuHome,
        extra_shards_dir: Option<&Path>,
    ) -> Result<WorkspaceInitReport> {
        let mut executed_steps = Vec::new();

        let home_report = home.ensure_initialized()?;
        executed_steps.push(format!(
            "Ensure global Sisu home -> {}",
            home_report.root.display()
        ));

        let project_dir = location.ensure_exists()?;
        let lang_report = language.initialize_project(&project_dir)?;
        executed_steps.extend(lang_report.executed_steps);

        let gitignore_path = location::ensure_minimal_gitignore(&project_dir)?;
        executed_steps.push(format!(
            "Ensure minimal .gitignore -> {}",
            gitignore_path.display()
        ));

        let sisu_dir = workspace_state::init_sisu_dir_record(&project_dir, workspace_spec)?;
        executed_steps.push(format!(
            "Write Sisu workspace files -> {}, {}, {}",
            sisu_dir.spec_path.display(),
            sisu_dir.state_path.display(),
            sisu_dir.shards_dir.display()
        ));

        let search_dirs = home.shard_search_dirs(extra_shards_dir);
        let (shard_status, active_shard_ids, dependency_matches, unpacked_shards) =
            resolve_and_unpack_shards(&project_dir, language, &search_dirs, &mut executed_steps)?;

        // Persist canonical active shard IDs (explicit or auto-detected) into `.sisu/spec.toml`.
        sync_active_shard_ids(&project_dir, &active_shard_ids)?;

        let shadow_git = ShadowGit::new(&project_dir);
        let (baseline_commit, newly_created) = shadow_git.ensure_initialized()?;
        let baseline_clean = shadow_git.is_clean()?;
        let shadow_step = if newly_created {
            format!(
                "Initialize shadow.git baseline ({baseline_commit}, clean: {baseline_clean}) -> {}",
                shadow_git.git_dir().display()
            )
        } else {
            format!(
                "Reuse existing shadow.git history ({baseline_commit}, clean: {baseline_clean}) -> {}",
                shadow_git.git_dir().display()
            )
        };
        executed_steps.push(shadow_step);

        Ok(WorkspaceInitReport {
            sisu_home_dir: home_report.root,
            project_dir: lang_report.project_dir,
            isolated_env_dir: lang_report.isolated_env_dir,
            gitignore_path,
            spec_path: sisu_dir.spec_path,
            state_path: sisu_dir.state_path,
            shards_dir: sisu_dir.shards_dir,
            shard_status,
            active_shard_ids,
            dependency_matches,
            unpacked_shards,
            shadow_git_dir: shadow_git.git_dir().to_path_buf(),
            baseline_commit,
            baseline_clean,
            executed_steps,
        })
    }

    /// Load an already-created project from `project_dir`, reusing its existing
    /// manifests, dependencies, isolated environment, `.sisu/state.toml`,
    /// `.sisu/shards/`, and `.sisu/shadow.git` history.
    ///
    /// - If `<project_dir>/.sisu/spec.toml` exists, resumes the Sisu workspace
    ///   (applying any explicit `overrides` while preserving `state.toml`).
    /// - If `<project_dir>` is an existing non-Sisu project, detects its language
    ///   and dependencies, preserves existing manifests/env, and attaches `.sisu/`
    ///   + `shadow.git` cleanly.
    #[allow(dead_code)]
    pub fn load_workspace(
        project_dir: impl AsRef<Path>,
        overrides: LoadOverrides,
    ) -> Result<LoadedWorkspace> {
        let home = SisuHome::resolve()?;
        Self::load_workspace_with_home(project_dir, overrides, &home)
    }

    /// Load an existing project using an explicit global [`SisuHome`].
    pub fn load_workspace_with_home(
        project_dir: impl AsRef<Path>,
        overrides: LoadOverrides,
        home: &SisuHome,
    ) -> Result<LoadedWorkspace> {
        let location = ProjectLocation::from_existing_dir(project_dir)?;
        let resolved_dir = location.project_path();

        if workspace_state::has_sisu_spec(&resolved_dir) {
            load_existing_sisu_workspace(location, overrides, home)
        } else {
            attach_existing_project(location, overrides, home)
        }
    }
}

fn load_existing_sisu_workspace(
    location: ProjectLocation,
    overrides: LoadOverrides,
    home: &SisuHome,
) -> Result<LoadedWorkspace> {
    let home_report = home.ensure_initialized()?;
    let project_dir = location.project_path();
    let saved_spec = workspace_state::load_workspace_spec(&project_dir)?;
    let state = workspace_state::load_workspace_state(&project_dir)?;

    let language_choice = overrides.language.unwrap_or(saved_spec.language);
    let framework_choice = match overrides.framework.clone() {
        Some(fw) => Some(fw),
        None => saved_spec.framework_spec()?,
    };
    let mut language =
        LanguageConfig::new(language_choice).with_optional_framework(framework_choice);
    if let Some(cmds) = overrides.verify_cmds.clone().filter(|c| !c.is_empty()) {
        language = language.with_verify_commands(cmds);
    } else if !saved_spec.verify_cmds.is_empty() {
        language = language.with_verify_commands(saved_spec.verify_cmds.clone());
    } else if !saved_spec.verify_cmd.trim().is_empty() {
        language = language.with_verify_commands(vec![saved_spec.verify_cmd.clone()]);
    }

    let mode_choice = overrides.mode.unwrap_or(saved_spec.mode);
    let prompt_text = overrides
        .user_prompt
        .clone()
        .unwrap_or_else(|| saved_spec.goal.clone());
    if overrides.user_prompt.is_none() && prompt_text.trim().is_empty() {
        bail!("this workspace has no task yet; pass --prompt to set one");
    }
    let mode = ModeConfig::new(mode_choice, prompt_text)?;

    let mut model = match overrides.model.clone() {
        Some(m) => m,
        None => {
            if saved_spec.model_source.is_empty() || saved_spec.model_name.is_empty() {
                bail!("this workspace has no model configured; specify a provider and model");
            }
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
    if overrides.num_ctx.is_some() {
        model = model.with_num_ctx(overrides.num_ctx);
    }

    let spec = SisuSpec::new(location, model, language, mode);
    let mut steps = vec![format!(
        "Ensure global Sisu home -> {}",
        home_report.root.display()
    )];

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
        || overrides.framework.is_some()
        || overrides.mode.is_some()
        || overrides.user_prompt.is_some()
        || overrides.verify_cmds.as_ref().is_some_and(|c| !c.is_empty());
    let sisu_dir = project_dir.join(workspace_state::SISU_DIR_NAME);
    let spec_path = if spec_changed {
        let mut workspace_spec = workspace_state::WorkspaceSpec::from_spec(&spec);
        workspace_spec.locked_paths = saved_spec.locked_paths;
        let p = workspace_state::write_workspace_spec_record(&project_dir, &workspace_spec)?;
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

    let shards_dir = shards::project_shards_dir(&project_dir);
    let search_dirs = home.shard_search_dirs(overrides.shards_dir.as_deref());
    let (shard_status, active_shard_ids, dependency_matches, unpacked_shards) =
        resolve_and_unpack_shards(&project_dir, &spec.language, &search_dirs, &mut steps)?;
    sync_active_shard_ids(&project_dir, &active_shard_ids)?;

    let shadow_git = ShadowGit::new(&project_dir);
    let (shadow_head, newly_created) = shadow_git.ensure_initialized()?;
    let shadow_clean = shadow_git.is_clean()?;
    steps.push(if newly_created {
        format!(
            "Initialized missing shadow.git baseline ({shadow_head}, clean: {shadow_clean}) -> {}",
            shadow_git.git_dir().display()
        )
    } else {
        format!(
            "Reused existing shadow.git history ({shadow_head}, clean: {shadow_clean}) -> {}",
            shadow_git.git_dir().display()
        )
    });

    let env = spec.language.inspect_existing(&project_dir);

    Ok(LoadedWorkspace {
        origin: WorkspaceOrigin::ExistingSisu,
        spec,
        state,
        env,
        sisu_home_dir: home_report.root,
        gitignore_path,
        spec_path,
        state_path,
        shards_dir,
        shard_status,
        active_shard_ids,
        dependency_matches,
        unpacked_shards,
        shadow_git_dir: shadow_git.git_dir().to_path_buf(),
        shadow_head,
        shadow_clean,
        steps,
    })
}

fn attach_existing_project(
    location: ProjectLocation,
    overrides: LoadOverrides,
    home: &SisuHome,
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
    let mut language =
        LanguageConfig::new(language_choice).with_optional_framework(overrides.framework);
    if let Some(cmds) = overrides.verify_cmds.filter(|c| !c.is_empty()) {
        language = language.with_verify_commands(cmds);
    }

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
    if overrides.num_ctx.is_some() {
        model = model.with_num_ctx(overrides.num_ctx);
    }

    let spec = SisuSpec::new(location, model, language, mode);
    let init_report = spec.initialize_workspace_with_home(home, overrides.shards_dir.as_deref())?;
    let state = workspace_state::load_workspace_state(&project_dir)?;
    let env = spec.language.inspect_existing(&project_dir);

    Ok(LoadedWorkspace {
        origin: WorkspaceOrigin::AttachedExisting,
        spec,
        state,
        env,
        sisu_home_dir: init_report.sisu_home_dir,
        gitignore_path: init_report.gitignore_path,
        spec_path: init_report.spec_path,
        state_path: init_report.state_path,
        shards_dir: init_report.shards_dir,
        shard_status: init_report.shard_status,
        active_shard_ids: init_report.active_shard_ids,
        dependency_matches: init_report.dependency_matches,
        unpacked_shards: init_report.unpacked_shards,
        shadow_git_dir: init_report.shadow_git_dir,
        shadow_head: init_report.baseline_commit,
        shadow_clean: init_report.baseline_clean,
        steps: init_report.executed_steps,
    })
}

fn sync_active_shard_ids(project_dir: &Path, active_shard_ids: &[String]) -> Result<()> {
    let mut ws_spec = workspace_state::load_workspace_spec(project_dir)?;
    let mut normalized: Vec<String> = active_shard_ids
        .iter()
        .map(|id| shards::normalize_shard_id(id))
        .filter(|id| !id.is_empty())
        .collect();
    normalized.sort();
    normalized.dedup();
    if ws_spec.active_shard_ids != normalized {
        ws_spec.active_shard_ids = normalized;
        workspace_state::write_workspace_spec_record(project_dir, &ws_spec)?;
    }
    Ok(())
}

fn resolve_and_unpack_shards(
    project_dir: &Path,
    language: &LanguageConfig,
    search_dirs: &[PathBuf],
    steps: &mut Vec<String>,
) -> Result<(
    ShardUnpackStatus,
    Vec<String>,
    Vec<DependencyShardStatus>,
    Vec<ShardUnpackStatus>,
)> {
    // Explicit --framework selection takes priority over manifest auto-detection.
    if let Some(framework) = language.framework.as_ref() {
        let status = shards::ensure_project_shard(
            project_dir,
            language.language,
            Some(framework),
            search_dirs,
        )?;
        steps.push(format!("Framework shard -> {status}"));
        let active_ids = vec![framework.shard_id(language.language)];
        let unpacked = vec![status.clone()];
        return Ok((status, active_ids, Vec::new(), unpacked));
    }

    // No explicit framework: dynamically detect dependencies from project manifests
    // and match against available local shards without hardcoding any framework.
    let detected = language.detect_dependencies(project_dir);
    let (matches, unpacked_shards) = shards::ensure_detected_project_shards(
        project_dir,
        language.language,
        &detected,
        search_dirs,
    )?;

    let mut active_ids = Vec::new();
    for item in &matches {
        match &item.outcome {
            ShardMatchOutcome::Matched(shard_id) => {
                active_ids.push(shards::normalize_shard_id(shard_id));
                steps.push(format!(
                    "Detected dependency '{}' ({}) -> Matched({shard_id})",
                    item.dependency.name, item.dependency.source_file
                ));
            }
            ShardMatchOutcome::Unmatched(warning) => {
                steps.push(format!("Shard warning -> {warning}"));
            }
        }
    }
    active_ids.sort();
    active_ids.dedup();

    for status in &unpacked_shards {
        steps.push(format!("Framework shard -> {status}"));
    }

    let primary_status = unpacked_shards
        .first()
        .cloned()
        .unwrap_or(ShardUnpackStatus::NotRequested);
    if matches.is_empty() {
        steps.push(format!("Framework shard -> {primary_status}"));
    }

    Ok((primary_status, active_ids, matches, unpacked_shards))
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
        if let Some(fw) = &self.language.framework {
            writeln!(
                f,
                "Framework     : {fw} (shard: {})",
                fw.shard_id(self.language.language)
            )?;
        }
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
        let home = SisuHome::from_dir(base.join("sisu-home")).unwrap();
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
        let init_report = initial_spec
            .initialize_workspace_with_home(&home, None)
            .unwrap();
        assert!(init_report.baseline_clean);

        // Simulate prior execution state in .sisu/state.toml.
        let saved_state = WorkspaceState {
            completed_steps: vec!["step 1: added serde derive".to_owned()],
            failed_hashes: vec!["deadbeef".to_owned()],
            ..Default::default()
        };
        std::fs::write(
            &init_report.state_path,
            toml::to_string_pretty(&saved_state).unwrap(),
        )
        .unwrap();

        let loaded =
            SisuSpec::load_workspace_with_home(&project_dir, LoadOverrides::default(), &home)
                .unwrap();
        assert_eq!(loaded.origin, WorkspaceOrigin::ExistingSisu);
        assert_eq!(loaded.spec.mode.user_prompt, "add json output");
        assert_eq!(loaded.spec.language.language, Language::Rust);
        assert_eq!(loaded.spec.model.model_name, "qwen2.5-coder:7b");
        assert_eq!(loaded.state, saved_state);
        assert_eq!(loaded.shadow_head, init_report.baseline_commit);
        assert!(loaded.shadow_clean);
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
        let home = SisuHome::from_dir(base.join("sisu-home")).unwrap();
        let project_dir = base.join("user-ts-app");
        std::fs::create_dir_all(project_dir.join("node_modules/chalk")).unwrap();
        std::fs::write(
            project_dir.join("package.json"),
            r#"{"name":"user-ts-app","dependencies":{"chalk":"^5.0.0"}}"#,
        )
        .unwrap();
        std::fs::write(project_dir.join("tsconfig.json"), "{}").unwrap();
        std::fs::write(project_dir.join(".gitignore"), "dist/\n").unwrap();

        let loaded = SisuSpec::load_workspace_with_home(
            &project_dir,
            LoadOverrides {
                user_prompt: Some("add cli flags".to_owned()),
                ..Default::default()
            },
            &home,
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
        assert!(project_dir.join(".sisu/shards").is_dir());
        assert!(project_dir.join(".sisu/shadow.git/HEAD").is_file());
        assert!(loaded.shadow_clean);
        assert!(!project_dir.join(".git").exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn full_bootstrap_loads_global_credentials_unpacks_only_needed_shard_and_takes_clean_baseline() {
        let base =
            std::env::temp_dir().join(format!("sisu-full-bootstrap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let home = SisuHome::from_dir(base.join("global-sisu-home")).unwrap();
        home.ensure_initialized().unwrap();

        // 1. Store API key in global ~/.sisu/credentials.toml (never in project files).
        let secret_key = "sk-ant-global-secret-never-in-project";
        home.set_api_key(ApiProvider::Anthropic, secret_key, None)
            .unwrap();

        // 2. Populate global ~/.sisu/shards/ with multiple compressed .tar.zst shards.
        let axum_src = base.join("pack-src-axum");
        std::fs::create_dir_all(&axum_src).unwrap();
        std::fs::write(
            axum_src.join("meta.json"),
            r#"{"language":"rust","framework":"axum","version":"0.8"}"#,
        )
        .unwrap();
        shards::pack_shard_archive(
            &axum_src,
            &home.shards_dir().join("rust_axum_0_8.tar.zst"),
        )
        .unwrap();

        let pydantic_src = base.join("pack-src-pydantic");
        std::fs::create_dir_all(&pydantic_src).unwrap();
        std::fs::write(pydantic_src.join("meta.json"), r#"{"framework":"pydantic"}"#).unwrap();
        shards::pack_shard_archive(
            &pydantic_src,
            &home.shards_dir().join("python_pydantic_2_14.tar.zst"),
        )
        .unwrap();

        // 3. Configure project: folder, Rust + axum 0.8.1, API Anthropic model, and goal.
        let project_dir = base.join("axum-api");
        std::fs::create_dir_all(project_dir.join("src")).unwrap();
        std::fs::write(
            project_dir.join("Cargo.toml"),
            "[package]\nname = \"axum-api\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        std::fs::write(project_dir.join("src/main.rs"), "fn main() {}\n").unwrap();

        let framework = FrameworkSpec::new("axum", "0.8.1").unwrap();
        let spec = SisuSpec::new(
            ProjectLocation::new(&base, "axum-api").unwrap(),
            ModelConfig::new(
                ModelSource::Api {
                    provider: ApiProvider::Anthropic,
                    api_key: None,
                    base_url: None,
                },
                "claude-sonnet-4-6",
            )
            .unwrap(),
            LanguageConfig::new(Language::Rust).with_framework(framework),
            ModeConfig::new(ExecutionMode::Build, "build a healthcheck route").unwrap(),
        );

        // Agent builds cleanly using global credentials.toml.
        let _agent = spec.build_agent_with_home(&home).unwrap();

        // Initialize workspace.
        let report = spec.initialize_workspace_with_home(&home, None).unwrap();
        assert!(report.baseline_clean);
        assert!(report.spec_path.is_file());
        assert!(report.state_path.is_file());
        assert!(report.shards_dir.is_dir());
        assert!(report.shadow_git_dir.join("HEAD").is_file());

        // Only rust_axum_0_8 was unpacked into .sisu/shards/ (python_pydantic_2_14 was NOT).
        assert_eq!(
            shards::list_unpacked_shards(&project_dir).unwrap(),
            vec!["rust_axum_0_8".to_owned()]
        );
        assert!(matches!(
            report.shard_status,
            ShardUnpackStatus::Unpacked {
                ref shard_id,
                files_extracted: 1,
                ..
            } if shard_id == "rust_axum_0_8"
        ));

        // Verify secret NEVER appears anywhere in project files (.sisu/spec.toml or state.toml).
        let raw_spec = std::fs::read_to_string(&report.spec_path).unwrap();
        let raw_state = std::fs::read_to_string(&report.state_path).unwrap();
        assert!(!raw_spec.contains(secret_key));
        assert!(!raw_state.contains(secret_key));
        assert!(raw_spec.contains("framework = \"axum\""));
        assert!(raw_spec.contains("framework_version = \"0.8\""));
        assert!(raw_spec.contains("shard_id = \"rust_axum_0_8\""));

        // Reloading restores framework/version, reuses the unpacked shard, and keeps clean baseline.
        let reloaded =
            SisuSpec::load_workspace_with_home(&project_dir, LoadOverrides::default(), &home)
                .unwrap();
        assert_eq!(reloaded.origin, WorkspaceOrigin::ExistingSisu);
        assert_eq!(
            reloaded.spec.language.shard_id().as_deref(),
            Some("rust_axum_0_8")
        );
        assert!(matches!(
            reloaded.shard_status,
            ShardUnpackStatus::AlreadyUnpacked { ref shard_id, .. }
            if shard_id == "rust_axum_0_8"
        ));
        assert_eq!(reloaded.shadow_head, report.baseline_commit);
        assert!(reloaded.shadow_clean);
        let _reloaded_agent = reloaded.spec.build_agent_with_home(&home).unwrap();

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn shadow_git_baseline_does_not_touch_existing_user_git_repo() {
        let base =
            std::env::temp_dir().join(format!("sisu-user-git-preserved-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let home = SisuHome::from_dir(base.join("sisu-home")).unwrap();
        let project_dir = base.join("existing-git-rs");
        std::fs::create_dir_all(project_dir.join("src")).unwrap();
        std::fs::write(
            project_dir.join("Cargo.toml"),
            "[package]\nname = \"existing-git-rs\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        std::fs::write(project_dir.join("src/main.rs"), "fn main() {}\n").unwrap();

        // Initialize a real user `.git` repository with one commit.
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(&project_dir)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        run(&["init"]);
        run(&["config", "user.name", "User"]);
        run(&["config", "user.email", "user@example.com"]);
        run(&["config", "commit.gpgsign", "false"]);
        run(&["add", "-A"]);
        run(&["commit", "-m", "user initial commit"]);
        let user_head_before = run(&["rev-parse", "HEAD"]);

        let loaded = SisuSpec::load_workspace_with_home(
            &project_dir,
            LoadOverrides {
                user_prompt: Some("add tests".to_owned()),
                ..Default::default()
            },
            &home,
        )
        .unwrap();

        assert!(loaded.shadow_clean);
        let user_head_after = run(&["rev-parse", "HEAD"]);
        assert_eq!(user_head_before, user_head_after);
        let user_last_msg = run(&["log", "-1", "--format=%s"]);
        assert_eq!(user_last_msg, "user initial commit");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn auto_detects_manifest_dependencies_and_matches_shards_non_fatally() {
        let base = std::env::temp_dir().join(format!(
            "sisu-auto-detect-shards-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let home = SisuHome::from_dir(base.join("sisu-home")).unwrap();
        home.ensure_initialized().unwrap();

        // Populate ONLY one shard archive (rust_axum_0_8) in global shards dir.
        let axum_src = base.join("axum-src");
        std::fs::create_dir_all(&axum_src).unwrap();
        std::fs::write(axum_src.join("meta.json"), r#"{"framework":"axum"}"#).unwrap();
        shards::pack_shard_archive(
            &axum_src,
            &home.shards_dir().join("rust_axum_0_8.tar.zst"),
        )
        .unwrap();

        // Create a Rust project declaring both `axum` (available shard) and `serde` (missing shard).
        let project_dir = base.join("auto-rs");
        std::fs::create_dir_all(project_dir.join("src")).unwrap();
        std::fs::write(
            project_dir.join("Cargo.toml"),
            r#"
[package]
name = "auto-rs"
version = "0.1.0"
edition = "2024"

[dependencies]
axum = "0.8.1"
serde = "1.0.210"
"#,
        )
        .unwrap();
        std::fs::write(project_dir.join("src/main.rs"), "fn main() {}\n").unwrap();

        // Attach WITHOUT specifying --framework: must dynamically match axum and warn on serde.
        let loaded = SisuSpec::load_workspace_with_home(
            &project_dir,
            LoadOverrides {
                user_prompt: Some("add health route".to_owned()),
                ..Default::default()
            },
            &home,
        )
        .unwrap();

        assert_eq!(loaded.origin, WorkspaceOrigin::AttachedExisting);
        assert!(loaded.shadow_clean);
        assert_eq!(loaded.dependency_matches.len(), 2);

        let axum_match = loaded
            .dependency_matches
            .iter()
            .find(|m| m.dependency.name == "axum")
            .unwrap();
        assert_eq!(
            axum_match.outcome,
            ShardMatchOutcome::Matched("rust_axum_0_8".to_owned())
        );

        let serde_match = loaded
            .dependency_matches
            .iter()
            .find(|m| m.dependency.name == "serde")
            .unwrap();
        assert!(matches!(serde_match.outcome, ShardMatchOutcome::Unmatched(_)));

        // Only rust_axum_0_8 was unpacked; missing serde shard did not fail setup.
        assert_eq!(
            shards::list_unpacked_shards(&project_dir).unwrap(),
            vec!["rust_axum_0_8".to_owned()]
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
