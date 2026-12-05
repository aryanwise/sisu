mod sisu_specs;

use std::io::{self, Write};
use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::{Parser, ValueEnum};

use crate::sisu_specs::{
    ApiProvider, ExecutionMode, Language, LanguageConfig, LoadOverrides, LoadedWorkspace,
    LocalProvider, ModeConfig, ModelConfig, ModelSource, ProjectLocation, SisuSpec,
    language_config, workspace_state,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum SourceKind {
    Local,
    Api,
}

#[derive(Debug, Parser)]
#[command(
    name = "sisu",
    about = "sisu — create or load project specs and test CLI wiring before execution"
)]
struct Cli {
    /// Load an existing project directory (resumes .sisu/ or attaches an existing repo with its deps)
    #[arg(long, alias = "open", value_name = "PATH")]
    load: Option<PathBuf>,

    /// Base directory where a new project folder will be created
    #[arg(long, short = 'l')]
    location: Option<PathBuf>,

    /// Name of the project folder inside --location
    #[arg(long, short = 'n')]
    name: Option<String>,

    /// Model source: local or api
    #[arg(long, short = 's', value_enum)]
    source: Option<SourceKind>,

    /// Provider name (local: ollama, llamacpp | api: openai, anthropic, gemini, openrouter)
    #[arg(long)]
    provider: Option<String>,

    /// Model identifier (e.g. qwen2.5-coder:7b, gpt-4o-mini, claude-sonnet-4-6)
    #[arg(long, short = 'm')]
    model: Option<String>,

    /// Optional custom base URL for the model provider
    #[arg(long)]
    base_url: Option<String>,

    /// Optional API key (otherwise read from the provider's standard env var)
    #[arg(long)]
    api_key: Option<String>,

    /// Optional sampling temperature
    #[arg(long)]
    temperature: Option<f64>,

    /// Optional max output tokens
    #[arg(long)]
    max_tokens: Option<u64>,

    /// Project language (python, typescript, rust)
    #[arg(long, value_enum)]
    language: Option<Language>,

    /// Execution mode (default: build; plan reserved for later)
    #[arg(long, value_enum)]
    mode: Option<ExecutionMode>,

    /// User task prompt describing what the model should build/do
    #[arg(long, short = 'p')]
    prompt: Option<String>,

    /// Force interactive prompting for any unspecified fields
    #[arg(long, short = 'i')]
    interactive: bool,

    /// Also initialize the project folder, isolated env, .gitignore, .sisu/ state, and shadow.git
    #[arg(long)]
    init: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    // Direct `--load <PATH>` path.
    if let Some(load_path) = cli.load.clone() {
        let loaded = run_load_flow(load_path, cli, false)?;
        print_loaded_workspace(&loaded);
        return Ok(());
    }

    let interactive = cli.interactive || cli.prompt.is_none();

    // Interactive mode lets the user choose between creating a new project or loading an existing one.
    if interactive && cli.location.is_none() && cli.name.is_none() {
        let action = prompt_with_default("Action (new/load)", "new")?;
        match action.to_ascii_lowercase().as_str() {
            "load" | "open" => {
                let raw_path = prompt_required("Existing project path")?;
                let loaded = run_load_flow(PathBuf::from(raw_path), cli, true)?;
                print_loaded_workspace(&loaded);
                return Ok(());
            }
            "new" => {}
            other => bail!("invalid action '{other}' (expected 'new' or 'load')"),
        }
    }

    let cli_init = cli.init;
    let spec = build_new_spec(cli, interactive)?;
    println!("\n{spec}");
    verify_rig_agent(&spec);

    let should_init = if cli_init {
        true
    } else if interactive {
        prompt_yes_no("Initialize workspace now? (y/N)", false)?
    } else {
        false
    };

    if should_init {
        let report = spec.initialize_workspace()?;
        println!("\n[init] Workspace initialized:");
        println!("  Project dir   : {}", report.project_dir.display());
        println!("  Isolated env  : {}", report.isolated_env_dir.display());
        println!("  .gitignore    : {}", report.gitignore_path.display());
        println!("  spec.toml     : {}", report.spec_path.display());
        println!("  state.toml    : {}", report.state_path.display());
        println!(
            "  shadow.git    : {} (baseline: {})",
            report.shadow_git_dir.display(),
            report.baseline_commit
        );
        println!("  Steps:");
        for step in report.executed_steps {
            println!("    - {step}");
        }
    }

    Ok(())
}

fn run_load_flow(
    project_path: PathBuf,
    cli: Cli,
    interactive: bool,
) -> Result<LoadedWorkspace> {
    let location = ProjectLocation::from_existing_dir(&project_path)?;
    let resolved_dir = location.project_path();
    let is_existing_sisu = workspace_state::has_sisu_spec(&resolved_dir);

    let has_explicit_model_flags = cli.source.is_some()
        || cli.provider.is_some()
        || cli.model.is_some()
        || cli.base_url.is_some();

    let model_override = if has_explicit_model_flags {
        Some(resolve_model_config(
            cli.source,
            cli.provider,
            cli.model,
            cli.base_url,
            cli.api_key.clone(),
            cli.temperature,
            cli.max_tokens,
            false,
        )?)
    } else if !is_existing_sisu && interactive {
        Some(resolve_model_config(
            None,
            None,
            None,
            None,
            cli.api_key.clone(),
            cli.temperature,
            cli.max_tokens,
            true,
        )?)
    } else {
        None
    };

    let language_override = match cli.language {
        Some(lang) => Some(lang),
        None if !is_existing_sisu && interactive => {
            if let Some(detected) = language_config::detect_language(&resolved_dir) {
                println!("Detected language: {detected}");
                Some(detected)
            } else {
                let raw = prompt_with_default("Language (python/typescript/rust)", "rust")?;
                Some(raw.parse()?)
            }
        }
        None => None,
    };

    let mode_override = match cli.mode {
        Some(m) => Some(m),
        None if !is_existing_sisu && interactive => {
            let raw = prompt_with_default("Mode (build/plan)", "build")?;
            Some(raw.parse()?)
        }
        None => None,
    };

    let prompt_override = match cli.prompt {
        Some(p) => Some(p),
        None if is_existing_sisu && interactive => {
            let saved = workspace_state::load_workspace_spec(&resolved_dir)?;
            prompt_optional(&format!(
                "Task prompt override (Enter to keep: \"{}\")",
                saved.goal
            ))?
        }
        None if !is_existing_sisu && (interactive || cli.interactive) => {
            Some(prompt_required("User prompt (what do you want sisu to do in this project?)")?)
        }
        None => None,
    };

    let overrides = LoadOverrides {
        model: model_override,
        api_key: cli.api_key,
        language: language_override,
        mode: mode_override,
        user_prompt: prompt_override,
        temperature: cli.temperature,
        max_tokens: cli.max_tokens,
    };

    SisuSpec::load_workspace(&resolved_dir, overrides)
}

fn print_loaded_workspace(loaded: &LoadedWorkspace) {
    println!("\n{}", loaded.spec);
    verify_rig_agent(&loaded.spec);

    let deps = if loaded.env.detected_dep_files.is_empty() {
        "none detected".to_owned()
    } else {
        loaded.env.detected_dep_files.join(", ")
    };

    println!("\n[load] {}:", loaded.origin);
    println!("  Project dir   : {}", loaded.spec.location.project_path().display());
    println!("  Deps/Manifest : {deps}");
    println!(
        "  Isolated env  : {} (present: {})",
        loaded
            .spec
            .language
            .isolated_env_path(&loaded.spec.location.project_path())
            .display(),
        loaded.env.has_isolated_env
    );
    println!("  .gitignore    : {}", loaded.gitignore_path.display());
    println!("  spec.toml     : {}", loaded.spec_path.display());
    println!("  state.toml    : {}", loaded.state_path.display());
    println!(
        "    completed_steps ({}) | failed_hashes ({})",
        loaded.state.completed_steps.len(),
        loaded.state.failed_hashes.len()
    );
    for step in &loaded.state.completed_steps {
        println!("      * {step}");
    }
    println!(
        "  shadow.git    : {} (HEAD: {})",
        loaded.shadow_git_dir.display(),
        loaded.shadow_head
    );
    println!("  Steps:");
    for step in &loaded.steps {
        println!("    - {step}");
    }
}

fn verify_rig_agent(spec: &SisuSpec) {
    match spec.build_agent() {
        Ok(_agent) => {
            println!("\n[rig] Agent initialized and ready for sisu_execution.");
        }
        Err(err) => {
            println!(
                "\n[rig] Model config recorded, but client needs setup before execution: {err}"
            );
        }
    }
}

fn build_new_spec(cli: Cli, interactive: bool) -> Result<SisuSpec> {
    // 1. Location
    let default_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let base_dir = match cli.location {
        Some(dir) => dir,
        None if interactive => {
            let raw = prompt_with_default("Project base location", &default_dir.to_string_lossy())?;
            PathBuf::from(raw)
        }
        None => default_dir,
    };

    let project_name = match cli.name {
        Some(name) => name,
        None if interactive => prompt_with_default("Project name", "sisu-project")?,
        None => "sisu-project".to_owned(),
    };
    let location = ProjectLocation::new(base_dir, project_name)?;

    // 2. Model config (Local or API via rig)
    let model = resolve_model_config(
        cli.source,
        cli.provider,
        cli.model,
        cli.base_url,
        cli.api_key,
        cli.temperature,
        cli.max_tokens,
        interactive,
    )?;

    // 3. Language config (Python, TypeScript, Rust)
    let language_choice = match cli.language {
        Some(lang) => lang,
        None if interactive => {
            let raw = prompt_with_default("Language (python/typescript/rust)", "rust")?;
            raw.parse()?
        }
        None => Language::Rust,
    };
    let language = LanguageConfig::new(language_choice);

    // 4. Mode config (Build default, Plan later) + User prompt
    let exec_mode = match cli.mode {
        Some(mode) => mode,
        None if interactive => {
            let raw = prompt_with_default("Mode (build/plan)", "build")?;
            raw.parse()?
        }
        None => ExecutionMode::default(),
    };

    let user_prompt = match cli.prompt {
        Some(p) => p,
        None => prompt_required("User prompt (what do you want sisu to build?)")?,
    };
    let mode = ModeConfig::new(exec_mode, user_prompt)?;

    Ok(SisuSpec::new(location, model, language, mode))
}

#[allow(clippy::too_many_arguments)]
fn resolve_model_config(
    source: Option<SourceKind>,
    provider: Option<String>,
    model: Option<String>,
    base_url: Option<String>,
    api_key: Option<String>,
    temperature: Option<f64>,
    max_tokens: Option<u64>,
    interactive: bool,
) -> Result<ModelConfig> {
    let source_kind = match source {
        Some(kind) => kind,
        None if interactive => {
            let raw = prompt_with_default("Model source (local/api)", "local")?;
            match raw.to_ascii_lowercase().as_str() {
                "local" => SourceKind::Local,
                "api" => SourceKind::Api,
                other => bail!("invalid source '{other}' (expected 'local' or 'api')"),
            }
        }
        None => SourceKind::Local,
    };

    let (model_source, default_model) = match source_kind {
        SourceKind::Local => {
            let provider_str = match provider {
                Some(p) => p,
                None if interactive => {
                    prompt_with_default("Local provider (ollama/llamacpp)", "ollama")?
                }
                None => "ollama".to_owned(),
            };
            let provider: LocalProvider = provider_str.parse()?;
            let base_url = match base_url {
                Some(url) => Some(url),
                None if interactive => prompt_optional(&format!(
                    "Base URL (Enter for default: {})",
                    provider.default_base_url()
                ))?,
                None => None,
            };
            (
                ModelSource::Local { provider, base_url },
                provider.default_model().to_owned(),
            )
        }
        SourceKind::Api => {
            let provider_str = match provider {
                Some(p) => p,
                None if interactive => prompt_with_default(
                    "API provider (openai/anthropic/gemini/openrouter)",
                    "openai",
                )?,
                None => "openai".to_owned(),
            };
            let provider: ApiProvider = provider_str.parse()?;
            let base_url = match base_url {
                Some(url) => Some(url),
                None if interactive => {
                    prompt_optional("Custom Base URL (Enter for provider default)")?
                }
                None => None,
            };
            (
                ModelSource::Api {
                    provider,
                    api_key,
                    base_url,
                },
                provider.default_model().to_owned(),
            )
        }
    };

    let model_name = match model {
        Some(name) => name,
        None if interactive => prompt_with_default("Model name", &default_model)?,
        None => default_model,
    };

    Ok(ModelConfig::new(model_source, model_name)?
        .with_temperature(temperature)
        .with_max_tokens(max_tokens))
}

fn prompt_with_default(label: &str, default: &str) -> Result<String> {
    print!("{label} [{default}]: ");
    io::stdout().flush()?;
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    let trimmed = input.trim();
    if trimmed.is_empty() {
        Ok(default.to_owned())
    } else {
        Ok(trimmed.to_owned())
    }
}

fn prompt_optional(label: &str) -> Result<Option<String>> {
    print!("{label}: ");
    io::stdout().flush()?;
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    let trimmed = input.trim();
    if trimmed.is_empty() {
        Ok(None)
    } else {
        Ok(Some(trimmed.to_owned()))
    }
}

fn prompt_required(label: &str) -> Result<String> {
    print!("{label}: ");
    io::stdout().flush()?;
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    let trimmed = input.trim();
    if trimmed.is_empty() {
        bail!("{label} is required");
    }
    Ok(trimmed.to_owned())
}

fn prompt_yes_no(label: &str, default: bool) -> Result<bool> {
    let default_str = if default { "y" } else { "n" };
    let answer = prompt_with_default(label, default_str)?;
    match answer.to_ascii_lowercase().as_str() {
        "y" | "yes" => Ok(true),
        "n" | "no" => Ok(false),
        other => bail!("invalid yes/no response '{other}' (expected 'y' or 'n')"),
    }
}
