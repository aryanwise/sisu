use std::collections::VecDeque;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};

use sisu::sisu_execution::judge::JudgeConfig;
use sisu::sisu_execution::plan::PlanConfig;
use sisu::sisu_execution::repair::RepairConfig;
use sisu::sisu_execution::{
    BoxFuture, ExecutionConfig, ExecutionLlm, ExecutionReport, ExecutionRunner, RigLlmClient,
};
use sisu::sisu_search::{SisuSearchEngine, build_shard_archive_from_jsonl, load_jsonl_file};
use sisu::sisu_specs::{
    ApiProvider, ExecutionMode, FrameworkSpec, Language, LanguageConfig, LoadOverrides,
    LoadedWorkspace, LocalProvider, ModeConfig, ModelConfig, ModelSource, ProjectLocation,
    SisuHome, SisuSpec, language_config, workspace_state,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum SourceKind {
    Local,
    Api,
}

#[derive(Debug, Parser)]
#[command(
    name = "sisu",
    about = "sisu — configure workspaces, pack framework shards, and run the deterministic execution pipeline"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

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

    /// Provider name (local: ollama, llamacpp, openai-compat | api: openai, anthropic, gemini, openrouter, groq, openai-compat)
    #[arg(long)]
    provider: Option<String>,

    /// Model identifier (e.g. qwen2.5-coder:7b, gpt-4o-mini, claude-sonnet-4-6)
    #[arg(long, short = 'm')]
    model: Option<String>,

    /// Optional custom base URL for the model provider
    #[arg(long)]
    base_url: Option<String>,

    /// Optional API key (otherwise read from env var or global ~/.sisu/credentials.toml)
    #[arg(long)]
    api_key: Option<String>,

    /// Save the provided --api-key to global ~/.sisu/credentials.toml (never inside project files)
    #[arg(long)]
    save_api_key: bool,

    /// Optional sampling temperature
    #[arg(long)]
    temperature: Option<f64>,

    /// Optional max output tokens
    #[arg(long)]
    max_tokens: Option<u64>,

    /// Optional context window size (Ollama `options.num_ctx`; defaults to 8192 for local Ollama)
    #[arg(long)]
    num_ctx: Option<u32>,

    /// Project language (python, typescript, rust)
    #[arg(long, value_enum)]
    language: Option<Language>,

    /// Optional framework name (e.g. pydantic, threejs, axum) or shorthand <name>@<version>
    #[arg(long)]
    framework: Option<String>,

    /// Optional framework version (e.g. 2.14 or 2.14.4; normalized to major.minor)
    #[arg(long)]
    framework_version: Option<String>,

    /// Optional verification command(s) (repeatable, e.g. --verify-cmd "pyright" --verify-cmd "pytest -q")
    #[arg(long = "verify-cmd", value_name = "CMD")]
    verify_cmds: Vec<String>,

    /// Optional extra directory containing compressed .tar.zst framework shards
    #[arg(long, global = true, value_name = "PATH")]
    shards_dir: Option<PathBuf>,

    /// Optional override for global Sisu home directory (default: $SISU_HOME or ~/.sisu)
    #[arg(long, global = true, value_name = "PATH")]
    sisu_home: Option<PathBuf>,

    /// Inspect global Sisu home paths and non-secret API credential status (also saves key if --save-api-key is set)
    #[arg(long)]
    auth_status: bool,

    /// Execution mode (default: build; plan reserved for later)
    #[arg(long, value_enum)]
    mode: Option<ExecutionMode>,

    /// User task prompt describing what the model should build/do
    #[arg(long, short = 'p')]
    prompt: Option<String>,

    /// Force interactive prompting for any unspecified fields
    #[arg(long, short = 'i')]
    interactive: bool,

    /// Also initialize the project folder, isolated env, .gitignore, .sisu/ state, framework shard, and shadow.git
    #[arg(long)]
    init: bool,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run the full `plan -> build -> checker -> repair/rollback -> optional judge` pipeline
    Run(RunArgs),
    /// Compile a generic JSONL knowledge pack into a `.tar.zst` framework shard archive
    PackShard(PackShardArgs),
}

#[derive(Debug, Args)]
struct RunArgs {
    /// Target project root directory (existing Sisu workspace or existing repo to attach)
    #[arg(long, alias = "dir", default_value = ".", value_name = "PATH")]
    project: PathBuf,

    /// Override or set the task goal prompt (required when attaching a non-Sisu project)
    #[arg(long, short = 'p')]
    prompt: Option<String>,

    /// Project language override (python, typescript, rust)
    #[arg(long, value_enum)]
    language: Option<Language>,

    /// Framework override (e.g. pydantic@2.14, axum@0.8, threejs@0.168)
    #[arg(long)]
    framework: Option<String>,

    /// Framework version (when not using <name>@<version> shorthand)
    #[arg(long)]
    framework_version: Option<String>,

    /// Model source override: local or api
    #[arg(long, short = 's', value_enum)]
    source: Option<SourceKind>,

    /// Provider override (local: ollama, llamacpp, openai-compat | api: openai, anthropic, gemini, openrouter, groq, openai-compat)
    #[arg(long)]
    provider: Option<String>,

    /// Model identifier override (e.g. qwen2.5-coder:7b, gpt-4o-mini, claude-sonnet-4-6)
    #[arg(long, short = 'm')]
    model: Option<String>,

    /// Custom base URL for local (e.g. http://localhost:11434 or http://localhost:11434/v1) or API provider
    #[arg(long)]
    base_url: Option<String>,

    /// Optional inline API key override (otherwise resolved from env vars or global $SISU_HOME/credentials.toml)
    #[arg(long)]
    api_key: Option<String>,

    /// Optional sampling temperature
    #[arg(long)]
    temperature: Option<f64>,

    /// Optional max output tokens
    #[arg(long)]
    max_tokens: Option<u64>,

    /// Optional context window size (Ollama `options.num_ctx`; defaults to 8192 for local Ollama)
    #[arg(long)]
    num_ctx: Option<u32>,

    /// Override deterministic verification command(s) for checker/ (repeatable)
    #[arg(long = "verify-cmd", value_name = "CMD")]
    verify_cmds: Vec<String>,

    /// Maximum bounded milestones allowed during Plan phase
    #[arg(long, default_value_t = 8)]
    max_milestones: usize,

    /// Maximum bounded repair retry attempts per milestone before rollback
    #[arg(long, default_value_t = 3)]
    max_retries: u32,

    /// Enable optional Judge verification after checker/ passes
    #[arg(long)]
    judge: bool,

    /// Optional user-defined guidance appended to the Judge system prompt
    #[arg(long)]
    judge_prompt: Option<String>,

    /// Optional separate Judge model source (local or api); defaults to reusing primary model
    #[arg(long, value_enum)]
    judge_source: Option<SourceKind>,

    /// Optional separate Judge provider name
    #[arg(long)]
    judge_provider: Option<String>,

    /// Optional separate Judge model identifier
    #[arg(long)]
    judge_model: Option<String>,

    /// Optional separate Judge provider base URL
    #[arg(long)]
    judge_base_url: Option<String>,

    /// Optional separate Judge inline API key override
    #[arg(long)]
    judge_api_key: Option<String>,

    /// Allow edits to non-locked paths outside milestone target_files
    #[arg(long)]
    allow_untargeted_edits: bool,

    /// Continue executing subsequent milestones even if one milestone fails
    #[arg(long)]
    continue_on_failure: bool,

    /// Deterministic offline test harness: JSON file containing an array of scripted LLM response strings
    #[arg(long, value_name = "PATH")]
    scripted_llm: Option<PathBuf>,

    /// Optional JSON file containing scripted Judge LLM response strings (requires --judge)
    #[arg(long, value_name = "PATH")]
    scripted_judge_llm: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct PackShardArgs {
    /// Path to source `.jsonl` knowledge pack file
    #[arg(long, short = 'i', value_name = "PATH")]
    input: PathBuf,

    /// Output `.tar.zst` shard archive path (defaults to `<SISU_HOME>/shards/<pack_id>.tar.zst`)
    #[arg(long, short = 'o', value_name = "PATH")]
    output: Option<PathBuf>,
}

/// Deterministic scripted `ExecutionLlm` loaded from a JSON array of strings
/// (used by `--scripted-llm` for offline CLI integration tests and CI).
struct FileScriptedLlm {
    responses: Mutex<VecDeque<String>>,
}

impl FileScriptedLlm {
    fn from_json_file(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read scripted LLM file {}", path.display()))?;
        let items: Vec<String> = serde_json::from_str(&raw).with_context(|| {
            format!(
                "failed to parse scripted LLM JSON array in {}",
                path.display()
            )
        })?;
        Ok(Self {
            responses: Mutex::new(items.into_iter().collect()),
        })
    }
}

impl ExecutionLlm for FileScriptedLlm {
    fn complete<'a>(&'a self, _prompt: &'a str) -> BoxFuture<'a, Result<String>> {
        let next = self
            .responses
            .lock()
            .expect("scripted llm lock")
            .pop_front();
        Box::pin(async move {
            next.ok_or_else(|| anyhow::anyhow!("scripted LLM ran out of responses"))
        })
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let sisu_home = match cli.sisu_home.as_ref() {
        Some(dir) => SisuHome::from_dir(dir)?,
        None => SisuHome::resolve()?,
    };
    let save_api_key = cli.save_api_key;
    let shards_dir = cli.shards_dir.clone();

    if let Some(command) = cli.command {
        return match command {
            Commands::Run(args) => {
                run_execution_command(args, &sisu_home, shards_dir.as_deref()).await
            }
            Commands::PackShard(args) => run_pack_shard_command(args, &sisu_home),
        };
    }

    if cli.auth_status {
        let _report = sisu_home.ensure_initialized()?;
        if save_api_key {
            let provider: ApiProvider = cli
                .provider
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("--save-api-key with --auth-status requires --provider"))?
                .parse()?;
            let key = cli
                .api_key
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("--save-api-key requires --api-key <KEY>"))?;
            let path = sisu_home.set_api_key(provider, key, cli.base_url.clone())?;
            println!(
                "[auth] Saved {provider} API key to global credentials store: {}",
                path.display()
            );
        }
        print_auth_status(&sisu_home)?;
        return Ok(());
    }

    // Direct `--load <PATH>` path.
    if let Some(load_path) = cli.load.clone() {
        let loaded = run_load_flow(load_path, cli, false, &sisu_home)?;
        if save_api_key {
            maybe_save_api_key(&loaded.spec.model, &sisu_home)?;
        }
        print_loaded_workspace(&loaded, &sisu_home);
        return Ok(());
    }

    let interactive = cli.interactive || cli.prompt.is_none();

    // Interactive mode lets the user choose between creating a new project or loading an existing one.
    if interactive && cli.location.is_none() && cli.name.is_none() {
        let action = prompt_with_default("Action (new/load)", "new")?;
        match action.to_ascii_lowercase().as_str() {
            "load" | "open" => {
                let raw_path = prompt_required("Existing project path")?;
                let loaded = run_load_flow(PathBuf::from(raw_path), cli, true, &sisu_home)?;
                if save_api_key {
                    maybe_save_api_key(&loaded.spec.model, &sisu_home)?;
                }
                print_loaded_workspace(&loaded, &sisu_home);
                return Ok(());
            }
            "new" => {}
            other => bail!("invalid action '{other}' (expected 'new' or 'load')"),
        }
    }

    let cli_init = cli.init;
    let spec = build_new_spec(cli, interactive)?;
    if save_api_key {
        maybe_save_api_key(&spec.model, &sisu_home)?;
    }

    println!("\n{spec}");
    verify_rig_agent(&spec, &sisu_home);

    let should_init = if cli_init {
        true
    } else if interactive {
        prompt_yes_no("Initialize workspace now? (y/N)", false)?
    } else {
        false
    };

    if should_init {
        let report = spec.initialize_workspace_with_home(&sisu_home, shards_dir.as_deref())?;
        println!("\n[init] Workspace initialized:");
        println!("  Sisu home     : {}", report.sisu_home_dir.display());
        println!("  Project dir   : {}", report.project_dir.display());
        println!("  Isolated env  : {}", report.isolated_env_dir.display());
        println!("  .gitignore    : {}", report.gitignore_path.display());
        println!("  spec.toml     : {}", report.spec_path.display());
        println!("  state.toml    : {}", report.state_path.display());
        println!("  shards/       : {}", report.shards_dir.display());
        println!("  shard status  : {}", report.shard_status);
        if !report.dependency_matches.is_empty() {
            println!("  dep matches   :");
            for m in &report.dependency_matches {
                println!("    - {} ({}) => {}", m.dependency.name, m.dependency.source_file, m.outcome);
            }
        }
        println!(
            "  shadow.git    : {} (baseline: {}, clean: {})",
            report.shadow_git_dir.display(),
            report.baseline_commit,
            report.baseline_clean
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
    sisu_home: &SisuHome,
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

    let framework_override = if cli.framework.is_some() || cli.framework_version.is_some() {
        resolve_framework_spec(cli.framework, cli.framework_version, interactive)?
    } else if !is_existing_sisu && interactive {
        resolve_framework_spec(None, None, true)?
    } else {
        None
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
        framework: framework_override,
        shards_dir: cli.shards_dir,
        mode: mode_override,
        user_prompt: prompt_override,
        verify_cmds: (!cli.verify_cmds.is_empty()).then_some(cli.verify_cmds),
        temperature: cli.temperature,
        max_tokens: cli.max_tokens,
        num_ctx: cli.num_ctx,
    };

    SisuSpec::load_workspace_with_home(&resolved_dir, overrides, sisu_home)
}

async fn run_execution_command(
    args: RunArgs,
    sisu_home: &SisuHome,
    shards_dir: Option<&Path>,
) -> Result<()> {
    let has_model_override = args.source.is_some()
        || args.provider.is_some()
        || args.model.is_some()
        || args.base_url.is_some();

    let model_override = if has_model_override {
        Some(resolve_model_config(
            args.source,
            args.provider,
            args.model,
            args.base_url,
            args.api_key.clone(),
            args.temperature,
            args.max_tokens,
            false,
        )?)
    } else {
        None
    };

    let framework_override = if args.framework.is_some() || args.framework_version.is_some() {
        resolve_framework_spec(args.framework, args.framework_version, false)?
    } else {
        None
    };

    let overrides = LoadOverrides {
        model: model_override,
        api_key: args.api_key,
        language: args.language,
        framework: framework_override,
        shards_dir: shards_dir.map(Path::to_path_buf),
        mode: Some(ExecutionMode::Build),
        user_prompt: args.prompt,
        verify_cmds: (!args.verify_cmds.is_empty()).then_some(args.verify_cmds),
        temperature: args.temperature,
        max_tokens: args.max_tokens,
        num_ctx: args.num_ctx,
    };

    let loaded = SisuSpec::load_workspace_with_home(&args.project, overrides, sisu_home)?;
    let project_dir = loaded.spec.location.project_path();
    let ws_spec = workspace_state::load_workspace_spec(&project_dir)?;

    // Open `<project>/.sisu/sisu.db` + `<project>/.sisu/search_index/` and hydrate all
    // unpacked shards under `<project>/.sisu/shards/` automatically.
    let search = SisuSearchEngine::open_workspace(&project_dir)?;
    let search_filter = ExecutionRunner::search_filter_for_workspace_dir(&ws_spec, &project_dir);

    println!("[run] Workspace     : {}", project_dir.display());
    println!("[run] Sisu home     : {}", loaded.sisu_home_dir.display());
    println!("[run] Language      : {}", loaded.spec.language);
    println!("[run] Model         : {}", loaded.spec.model);
    println!(
        "[run] Verify cmds   : {}",
        ws_spec.effective_verify_cmds().join(" && ")
    );
    println!(
        "[run] Active shards : {}",
        if loaded.active_shard_ids.is_empty() {
            "none".to_owned()
        } else {
            loaded.active_shard_ids.join(", ")
        }
    );
    println!(
        "[run] Hydrated packs: {}",
        search
            .db()
            .list_packs()?
            .iter()
            .map(|p| format!("{} ({} records)", p.pack_id, p.record_count))
            .collect::<Vec<_>>()
            .join(", ")
    );
    println!("[run] Search scope  : {:?}", search_filter.effective_pack_ids());

    let primary_llm: Box<dyn ExecutionLlm> = match args.scripted_llm.as_deref() {
        Some(path) => {
            println!("[run] LLM backend   : scripted ({})", path.display());
            Box::new(FileScriptedLlm::from_json_file(path)?)
        }
        None => {
            println!("[run] LLM backend   : rig ({})", loaded.spec.model);
            Box::new(RigLlmClient::from_spec(&loaded.spec, sisu_home)?)
        }
    };

    let has_separate_judge_model = args.judge_source.is_some()
        || args.judge_provider.is_some()
        || args.judge_model.is_some()
        || args.judge_base_url.is_some();

    let judge_llm_owned: Option<Box<dyn ExecutionLlm>> = if args.judge {
        if let Some(script_path) = args.scripted_judge_llm.as_deref() {
            Some(Box::new(FileScriptedLlm::from_json_file(script_path)?))
        } else if has_separate_judge_model {
            let judge_model = resolve_model_config(
                args.judge_source,
                args.judge_provider,
                args.judge_model,
                args.judge_base_url,
                args.judge_api_key,
                args.temperature,
                args.max_tokens,
                false,
            )?;
            Some(Box::new(RigLlmClient::from_model_config(
                &judge_model,
                &loaded.spec.system_prompt,
                sisu_home,
            )?))
        } else {
            None
        }
    } else {
        None
    };

    let mut judge_cfg = if args.judge {
        JudgeConfig::enabled_reusing_primary(args.judge_prompt)
    } else {
        JudgeConfig::disabled()
    };
    judge_cfg.enforce_target_files = !args.allow_untargeted_edits;

    let exec_cfg = ExecutionConfig {
        plan: PlanConfig {
            max_milestones: args.max_milestones,
            ..PlanConfig::default()
        },
        repair: RepairConfig {
            max_retries: args.max_retries,
            enforce_target_files: !args.allow_untargeted_edits,
            ..RepairConfig::default()
        },
        judge: judge_cfg,
        enforce_target_files: !args.allow_untargeted_edits,
        stop_on_milestone_failure: !args.continue_on_failure,
    };

    let runner = ExecutionRunner::new(exec_cfg);
    let report = runner
        .run(
            &project_dir,
            &loaded.spec.language,
            &search,
            primary_llm.as_ref(),
            judge_llm_owned.as_deref(),
        )
        .await?;

    print_execution_report(&report);

    if !report.all_passed {
        bail!("execution finished with one or more failed milestones");
    }
    Ok(())
}

fn run_pack_shard_command(args: PackShardArgs, sisu_home: &SisuHome) -> Result<()> {
    let records = load_jsonl_file(&args.input)?;
    let Some(first) = records.first() else {
        bail!("JSONL file {} contains zero records", args.input.display());
    };
    let output = match args.output {
        Some(path) => path,
        None => {
            sisu_home.ensure_initialized()?;
            sisu_home
                .shards_dir()
                .join(format!("{}.tar.zst", first.pack_id))
        }
    };
    let meta = build_shard_archive_from_jsonl(&args.input, &output)?;
    println!(
        "[pack-shard] Packed {} ({} records) -> {}",
        meta.pack_id,
        meta.record_count,
        output.display()
    );
    Ok(())
}

fn print_execution_report(report: &ExecutionReport) {
    println!("\n[run] Execution summary:");
    println!("  Goal          : {}", report.plan.goal);
    println!("  Plan hits     : {}", report.plan.retrieved_plan_hits.len());
    if report.plan.replan_attempts > 0 {
        println!("  Re-plan tries : {}", report.plan.replan_attempts);
    }
    println!("  Milestones    : {}", report.milestone_runs.len());
    for run in &report.milestone_runs {
        let repairs = run
            .repair_outcome
            .as_ref()
            .map(|r| r.attempts.len())
            .unwrap_or(0);
        let judge_str = run
            .judge_outcome
            .as_ref()
            .map(|j| {
                if j.final_verdict.approved {
                    if j.revision_attempted {
                        "revised+approved".to_owned()
                    } else {
                        "approved".to_owned()
                    }
                } else if j.revision_passed_checker {
                    "revised+passed".to_owned()
                } else {
                    "rejected(kept passing snapshot)".to_owned()
                }
            })
            .unwrap_or_else(|| "disabled".to_owned());
        println!(
            "    - [{}] {} | passed: {} | repairs: {} | judge: {} | snapshot: {}",
            run.milestone.id,
            run.milestone.title,
            run.final_passed,
            repairs,
            judge_str,
            run.final_snapshot.as_deref().unwrap_or("none")
        );
        if let Some(ref repair) = run.repair_outcome {
            for att in &repair.attempts {
                let hash_short = att
                    .patch_hash
                    .as_deref()
                    .map(|h| &h[..h.len().min(8)])
                    .unwrap_or("-");
                println!(
                    "        attempt {} ({:?}) | parse:{} | syntax_err:{} | dup:{} | exits:{:?} | passed:{} | hash:{}{}",
                    att.attempt,
                    att.escalation_level,
                    if att.parse_ok { "ok" } else { "err" },
                    att.syntax_precheck_failed,
                    att.skipped_duplicate,
                    att.verifier_exit_codes,
                    att.checker_passed,
                    hash_short,
                    if let Some(ref err) = att.parse_error {
                        format!(" | parse_err: {err}")
                    } else if !att.gate_failure_reasons.is_empty() {
                        format!(" | gate: {}", att.gate_failure_reasons.join("; "))
                    } else {
                        String::new()
                    }
                );
            }
        }
    }
    if let Some(ref phase) = report.final_state.last_failed_phase {
        println!(
            "  Failed phase  : {}{}",
            phase,
            report
                .final_state
                .last_error
                .as_deref()
                .map(|e| format!(" ({e})"))
                .unwrap_or_default()
        );
    }
    println!("  All passed    : {}", report.all_passed);
}

fn print_loaded_workspace(loaded: &LoadedWorkspace, sisu_home: &SisuHome) {
    println!("\n{}", loaded.spec);
    verify_rig_agent(&loaded.spec, sisu_home);

    let deps = if loaded.env.detected_dep_files.is_empty() {
        "none detected".to_owned()
    } else {
        loaded.env.detected_dep_files.join(", ")
    };

    println!("\n[load] {}:", loaded.origin);
    println!("  Sisu home     : {}", loaded.sisu_home_dir.display());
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
        "    completed_steps ({}) | failed_hashes ({}) | milestones ({})",
        loaded.state.completed_steps.len(),
        loaded.state.failed_hashes.len(),
        loaded.state.milestones.len()
    );
    for step in &loaded.state.completed_steps {
        println!("      * {step}");
    }
    println!("  shards/       : {}", loaded.shards_dir.display());
    println!("  shard status  : {}", loaded.shard_status);
    if !loaded.dependency_matches.is_empty() {
        println!("  dep matches   :");
        for m in &loaded.dependency_matches {
            println!("    - {} ({}) => {}", m.dependency.name, m.dependency.source_file, m.outcome);
        }
    }
    println!(
        "  shadow.git    : {} (HEAD: {}, clean: {})",
        loaded.shadow_git_dir.display(),
        loaded.shadow_head,
        loaded.shadow_clean
    );
    println!("  Steps:");
    for step in &loaded.steps {
        println!("    - {step}");
    }
}

fn verify_rig_agent(spec: &SisuSpec, sisu_home: &SisuHome) {
    if let Ok(Some(source)) = spec.model.resolve_credential_source(sisu_home) {
        println!("\n[auth] Resolved API key from {source}");
    }
    match spec.build_agent_with_home(sisu_home) {
        Ok(_agent) => {
            println!("[rig] Agent initialized and ready for sisu_execution.");
        }
        Err(err) => {
            println!(
                "[rig] Model config recorded, but client needs setup before execution: {err}"
            );
        }
    }
}

fn print_auth_status(sisu_home: &SisuHome) -> Result<()> {
    println!("[sisu-home] Global Sisu directory:");
    println!("  Root          : {}", sisu_home.root().display());
    println!("  config.toml   : {}", sisu_home.config_path().display());
    println!("  credentials   : {}", sisu_home.credentials_path().display());
    println!("  shards/       : {}", sisu_home.shards_dir().display());
    println!("\n[auth] Provider credential status:");
    for status in sisu_home.provider_statuses()? {
        if status.configured {
            let source = status
                .source
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_else(|| "configured".to_owned());
            let hint = status.key_hint.as_deref().unwrap_or("****");
            let url_note = if status.has_custom_base_url {
                ", custom base_url"
            } else {
                ""
            };
            println!(
                "  - {:<10} : configured ({hint}, source: {source}{url_note})",
                status.provider.key_name()
            );
        } else {
            println!(
                "  - {:<10} : not configured (set {} or [providers.{}] in credentials.toml)",
                status.provider.key_name(),
                status.env_var,
                status.provider.key_name()
            );
        }
    }
    Ok(())
}

fn maybe_save_api_key(model: &ModelConfig, sisu_home: &SisuHome) -> Result<()> {
    match &model.source {
        ModelSource::Api {
            provider,
            api_key: Some(key),
            base_url,
        } => {
            let path = sisu_home.set_api_key(*provider, key, base_url.clone())?;
            println!(
                "\n[auth] Saved {provider} API key to global credentials store: {}",
                path.display()
            );
            Ok(())
        }
        ModelSource::Api { api_key: None, .. } => {
            bail!("--save-api-key requires --api-key <KEY>")
        }
        ModelSource::Local { .. } => {
            bail!("--save-api-key only applies to API model sources")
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
    )?
    .with_num_ctx(cli.num_ctx);

    // 3. Language + optional framework/version
    let language_choice = match cli.language {
        Some(lang) => lang,
        None if interactive => {
            let raw = prompt_with_default("Language (python/typescript/rust)", "rust")?;
            raw.parse()?
        }
        None => Language::Rust,
    };
    let framework = resolve_framework_spec(cli.framework, cli.framework_version, interactive)?;
    let mut language = LanguageConfig::new(language_choice).with_optional_framework(framework);
    if !cli.verify_cmds.is_empty() {
        language = language.with_verify_commands(cli.verify_cmds);
    }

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

fn resolve_framework_spec(
    framework: Option<String>,
    framework_version: Option<String>,
    interactive: bool,
) -> Result<Option<FrameworkSpec>> {
    match (framework, framework_version) {
        (Some(name), Some(ver)) => Ok(Some(FrameworkSpec::new(name, ver)?)),
        (Some(raw), None) => {
            if raw.contains("==") || raw.contains('@') || raw.contains(':') {
                Ok(Some(FrameworkSpec::parse(&raw)?))
            } else if interactive {
                let ver = prompt_required(&format!("Framework version for {raw} (e.g. 2.14)"))?;
                Ok(Some(FrameworkSpec::new(raw, ver)?))
            } else {
                bail!(
                    "--framework '{raw}' requires --framework-version <VERSION> (or pass --framework {raw}@<VERSION>)"
                );
            }
        }
        (None, Some(ver)) => {
            bail!("--framework-version '{ver}' requires --framework <NAME>");
        }
        (None, None) => {
            if interactive {
                let raw = prompt_optional(
                    "Framework (optional, e.g. pydantic@2.14, threejs@0.168, axum@0.8; Enter to skip)",
                )?;
                match raw {
                    None => Ok(None),
                    Some(spec_str) => {
                        if spec_str.contains("==")
                            || spec_str.contains('@')
                            || spec_str.contains(':')
                        {
                            Ok(Some(FrameworkSpec::parse(&spec_str)?))
                        } else {
                            let ver = prompt_required(&format!(
                                "Framework version for {spec_str} (e.g. 2.14)"
                            ))?;
                            Ok(Some(FrameworkSpec::new(spec_str, ver)?))
                        }
                    }
                }
            } else {
                Ok(None)
            }
        }
    }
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
                    prompt_with_default("Local provider (ollama/llamacpp/openai-compat)", "ollama")?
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
                    "API provider (openai/anthropic/gemini/openrouter/groq/openai-compat)",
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
