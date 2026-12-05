mod sisu_specs;

use std::io::{self, Write};
use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::{Parser, ValueEnum};

use crate::sisu_specs::{
    ApiProvider, ExecutionMode, Language, LanguageConfig, LocalProvider, ModeConfig, ModelConfig,
    ModelSource, ProjectLocation, SisuSpec,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum SourceKind {
    Local,
    Api,
}

#[derive(Debug, Parser)]
#[command(
    name = "sisu",
    about = "sisu — configure project specs and test CLI wiring before execution"
)]
struct Cli {
    /// Base directory where the project folder will be created/opened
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
    let cli_init = cli.init;
    let interactive = cli.interactive || cli.prompt.is_none();

    let spec = build_spec(cli, interactive)?;
    println!("\n{spec}");

    // Verify rig agent construction against the configured model and system prompt.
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

fn build_spec(cli: Cli, interactive: bool) -> Result<SisuSpec> {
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
    let source_kind = match cli.source {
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
            let provider_str = match cli.provider {
                Some(p) => p,
                None if interactive => {
                    prompt_with_default("Local provider (ollama/llamacpp)", "ollama")?
                }
                None => "ollama".to_owned(),
            };
            let provider: LocalProvider = provider_str.parse()?;
            let base_url = match cli.base_url {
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
            let provider_str = match cli.provider {
                Some(p) => p,
                None if interactive => prompt_with_default(
                    "API provider (openai/anthropic/gemini/openrouter)",
                    "openai",
                )?,
                None => "openai".to_owned(),
            };
            let provider: ApiProvider = provider_str.parse()?;
            let base_url = match cli.base_url {
                Some(url) => Some(url),
                None if interactive => {
                    prompt_optional("Custom Base URL (Enter for provider default)")?
                }
                None => None,
            };
            (
                ModelSource::Api {
                    provider,
                    api_key: cli.api_key,
                    base_url,
                },
                provider.default_model().to_owned(),
            )
        }
    };

    let model_name = match cli.model {
        Some(name) => name,
        None if interactive => prompt_with_default("Model name", &default_model)?,
        None => default_model,
    };

    let model = ModelConfig::new(model_source, model_name)?
        .with_temperature(cli.temperature)
        .with_max_tokens(cli.max_tokens);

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
