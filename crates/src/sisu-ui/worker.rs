use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use sisu::scripted_llm::FileScriptedLlm;
use sisu::sisu_execution::checker::{CheckReport, CommandCheckResult, MilestoneGateFailure};
use sisu::sisu_execution::judge::{JudgeConfig, JudgeVerdict};
use sisu::sisu_execution::plan::{PlanConfig, PlannedMilestone};
use sisu::sisu_execution::repair::{RepairAttemptRecord, RepairConfig};
use sisu::sisu_execution::{
    ExecutionCancelled, ExecutionConfig, ExecutionEvent, ExecutionLlm, ExecutionRunner,
    RigLlmClient,
};
use sisu::sisu_search::{
    RerankLogRecord, SearchDb, SisuSearchEngine, build_shard_archive_from_jsonl, load_jsonl_file,
};
use sisu::sisu_specs::language_config::detect_language;
use sisu::sisu_specs::shards::{
    discover_available_shards, ensure_detected_project_shards, ensure_project_shard,
    match_dependencies_to_shards,
};
use sisu::sisu_specs::workspace_state::{has_sisu_spec, load_workspace_spec, load_workspace_state};
use sisu::sisu_specs::{
    ApiProvider, AvailableShard, DependencyShardStatus, ExecutionMode, FrameworkSpec, GlobalConfig,
    Language, LanguageConfig, LoadOverrides, ModeConfig, ModelConfig, ModelSource, ProjectLocation,
    ProviderAuthStatus, ShadowGit, SisuHome, SisuSpec, WorkspaceSpec, WorkspaceState,
    detect_dependencies,
};

const HISTORY_LIMIT: usize = 50;
const RETRIEVAL_LIMIT: usize = 120;
const MAX_DETAIL_BYTES: usize = 16 * 1024;
const MAX_PATCH_BYTES: usize = 128 * 1024;

#[derive(Clone)]
pub struct RunOptions {
    pub max_milestones: usize,
    pub max_retries: u32,
    pub judge: bool,
    pub judge_prompt: Option<String>,
    pub judge_model: Option<ModelConfig>,
    pub scripted_llm: Option<PathBuf>,
    pub scripted_judge_llm: Option<PathBuf>,
    pub allow_untargeted_edits: bool,
    pub continue_on_failure: bool,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            max_milestones: PlanConfig::default().max_milestones,
            max_retries: RepairConfig::default().max_retries,
            judge: false,
            judge_prompt: None,
            judge_model: None,
            scripted_llm: None,
            scripted_judge_llm: None,
            allow_untargeted_edits: false,
            continue_on_failure: false,
        }
    }
}

pub struct RunRequest {
    pub root: PathBuf,
    pub prompt: String,
    pub mode: ExecutionMode,
    pub model: Option<ModelConfig>,
    pub language: Option<Language>,
    pub framework: Option<FrameworkSpec>,
    pub verify_cmds: Option<Vec<String>>,
    pub shards_dir: Option<PathBuf>,
    pub options: RunOptions,
}

pub struct CreateRequest {
    pub parent: PathBuf,
    pub name: String,
    pub language: Language,
    pub model: Option<ModelConfig>,
    pub framework: Option<FrameworkSpec>,
    pub verify_cmds: Option<Vec<String>>,
    pub shards_dir: Option<PathBuf>,
}

pub enum Request {
    Inspect(PathBuf),
    Create(CreateRequest),
    SetHome(Option<PathBuf>),
    SaveDefaults {
        model: Option<ModelConfig>,
        language: Option<Language>,
    },
    SaveHomePaths {
        install_dir: Option<PathBuf>,
        shard_search_paths: Vec<PathBuf>,
    },
    Run(RunRequest),
    Diff {
        root: PathBuf,
        commit: String,
    },
    PackShard {
        input: PathBuf,
        output: Option<PathBuf>,
    },
    SaveCredential {
        provider: ApiProvider,
        key: String,
        base_url: Option<String>,
    },
    RemoveCredential(ApiProvider),
}

#[derive(Clone)]
pub struct HistoryEntry {
    pub commit: String,
    pub base: Option<String>,
    pub subject: String,
    pub timestamp: String,
}

pub struct WorkspaceSnapshot {
    pub root: PathBuf,
    pub spec: Option<WorkspaceSpec>,
    pub state: WorkspaceState,
    pub language: Option<Language>,
    pub clean: Option<bool>,
    pub history: Vec<HistoryEntry>,
    pub retrieval: Vec<RerankLogRecord>,
    pub shards: Vec<AvailableShard>,
    pub active_shards: Vec<String>,
    pub dependencies: Vec<DependencyShardStatus>,
    pub providers: Vec<ProviderAuthStatus>,
    pub warnings: Vec<String>,
}

pub struct HomeSnapshot {
    pub root: PathBuf,
    pub config_path: PathBuf,
    pub credentials_path: PathBuf,
    pub shards_dir: PathBuf,
    pub config: GlobalConfig,
}

pub enum RunStatus {
    Succeeded,
    Failed(String),
    Cancelled,
}

pub enum Event {
    Workspace(Box<WorkspaceSnapshot>),
    Setup(Vec<String>),
    Home(HomeSnapshot),
    Progress(Box<ExecutionEvent>),
    Telemetry(Vec<RerankLogRecord>),
    Finished(RunStatus),
    Diff { commit: String, patch: String },
    Providers(Vec<ProviderAuthStatus>),
    Message(String),
    Error(String),
}

type ActiveRun = Arc<Mutex<Option<Arc<AtomicBool>>>>;

struct Work {
    request: Request,
    cancel: Option<Arc<AtomicBool>>,
}

/// Owns the command queue. The worker exclusively owns the Tokio runtime and SQLite handles.
pub struct Worker {
    requests: Sender<Work>,
    events: Receiver<Event>,
    active: ActiveRun,
}

impl Worker {
    pub fn new() -> Result<Self> {
        let (requests, incoming) = mpsc::channel();
        let (outgoing, events) = mpsc::channel();
        let active = ActiveRun::default();
        let worker_active = active.clone();
        thread::Builder::new()
            .name("sisu-worker".into())
            .spawn(move || worker_loop(incoming, outgoing, worker_active))
            .context("Could not start the Sisu worker")?;
        Ok(Self {
            requests,
            events,
            active,
        })
    }

    pub fn submit(&self, request: Request) -> Result<()> {
        let mut active = self.active.lock().expect("Sisu worker lock poisoned");
        let cancel = if matches!(&request, Request::Run(_)) {
            if active.is_some() {
                bail!("A Sisu run is already active")
            }
            let token = Arc::new(AtomicBool::new(false));
            *active = Some(token.clone());
            Some(token)
        } else {
            None
        };
        if let Err(failed) = self.requests.send(Work { request, cancel }) {
            if failed.0.cancel.is_some() {
                *active = None;
            }
            bail!("The Sisu worker has stopped")
        }
        Ok(())
    }

    pub fn try_recv(&self) -> std::result::Result<Event, TryRecvError> {
        self.events.try_recv()
    }

    pub fn stop(&self) {
        let active = self.active.lock().expect("Sisu worker lock poisoned");
        if let Some(cancel) = &*active {
            cancel.store(true, Ordering::Release);
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop();
    }
}

fn worker_loop(incoming: Receiver<Work>, outgoing: Sender<Event>, active: ActiveRun) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(_) => {
            let _ = outgoing.send(Event::Error("Could not initialize the Sisu runtime".into()));
            return;
        }
    };
    let default_home = match SisuHome::resolve() {
        Ok(home) => home,
        Err(_) => {
            let _ = outgoing.send(Event::Error("Could not locate the global Sisu home".into()));
            return;
        }
    };
    let mut home = match default_home.load_desktop_home() {
        Ok(Some(selected)) => selected,
        Ok(None) => default_home.clone(),
        Err(_) => {
            let _ = outgoing.send(Event::Error(
                "Could not load the saved desktop Sisu home; using the default home".into(),
            ));
            default_home.clone()
        }
    };
    send_home(&outgoing, &home, &Redactor::new(&home, None));
    send_providers(&outgoing, &home);

    let mut selected_workspace = None;
    while let Ok(Work { request, cancel }) = incoming.recv() {
        let redactor = Redactor::new(&home, Some(&request));
        if let Request::Run(request) = request {
            let root = request.root.clone();
            let cancel = cancel.expect("run requests include a cancellation token");
            let result = runtime.block_on(run(request, &home, &cancel, &outgoing, &redactor));
            let status = match result {
                Ok(true) => RunStatus::Succeeded,
                Ok(false) => RunStatus::Failed("One or more milestones failed verification".into()),
                Err(error) if error.is::<ExecutionCancelled>() => RunStatus::Cancelled,
                Err(error) => RunStatus::Failed(redactor.text(format!("{error:#}"))),
            };
            *active.lock().expect("Sisu worker lock poisoned") = None;
            let _ = outgoing.send(Event::Finished(status));
            if let Ok(snapshot) = inspect_workspace(&root, &home, &redactor) {
                let _ = outgoing.send(Event::Workspace(Box::new(snapshot)));
            }
            continue;
        }

        let result = match request {
            Request::Inspect(root) => inspect_workspace(&root, &home, &redactor).map(|snapshot| {
                selected_workspace = Some(snapshot.root.clone());
                let _ = outgoing.send(Event::Workspace(Box::new(snapshot)));
            }),
            Request::Create(request) => {
                create_workspace(request, &home, &redactor).map(|(snapshot, steps)| {
                    let summary =
                        redactor.text(format!("Created workspace at {}", snapshot.root.display()));
                    selected_workspace = Some(snapshot.root.clone());
                    let _ = outgoing.send(Event::Workspace(Box::new(snapshot)));
                    let _ = outgoing.send(Event::Setup(steps));
                    let _ = outgoing.send(Event::Message(summary));
                })
            }
            Request::SetHome(path) => {
                select_home(&default_home, path, selected_workspace.as_deref()).map(|selected| {
                    home = selected;
                    let redactor = Redactor::new(&home, None);
                    send_home(&outgoing, &home, &redactor);
                    send_providers(&outgoing, &home);
                    if let Some(root) = &selected_workspace
                        && let Ok(snapshot) = inspect_workspace(root, &home, &redactor)
                    {
                        let _ = outgoing.send(Event::Workspace(Box::new(snapshot)));
                    }
                    let _ = outgoing.send(Event::Message("Sisu home updated".into()));
                })
            }
            Request::SaveDefaults { model, language } => {
                save_defaults(&home, model, language, &redactor).map(|()| {
                    send_home(&outgoing, &home, &redactor);
                    let _ =
                        outgoing.send(Event::Message("Saved defaults for new workspaces".into()));
                })
            }
            Request::SaveHomePaths {
                install_dir,
                shard_search_paths,
            } => update_home_config(&home, |config| {
                config.install_dir = install_dir;
                config.shard_search_paths = shard_search_paths;
            })
            .map(|()| {
                send_home(&outgoing, &home, &redactor);
                if let Some(root) = &selected_workspace
                    && let Ok(snapshot) = inspect_workspace(root, &home, &redactor)
                {
                    let _ = outgoing.send(Event::Workspace(Box::new(snapshot)));
                }
                let _ = outgoing.send(Event::Message("Saved Sisu home paths".into()));
            }),
            Request::Diff { root, commit } => read_diff(&root, &commit).map(|patch| {
                let _ = outgoing.send(Event::Diff {
                    commit,
                    patch: redactor.patch(patch),
                });
            }),
            Request::PackShard { input, output } => {
                pack_shard(&home, &input, output).map(|packed| {
                    let _ = outgoing.send(Event::Message(redactor.text(packed)));
                    if let Some(root) = &selected_workspace {
                        if let Ok(snapshot) = inspect_workspace(root, &home, &redactor) {
                            let _ = outgoing.send(Event::Workspace(Box::new(snapshot)));
                        }
                    }
                })
            }
            Request::SaveCredential {
                provider,
                key,
                base_url,
            } => redactor
                .check_endpoint(base_url.as_deref())
                .and_then(|_| write_credential(&home, &outgoing, provider, Some((key, base_url)))),
            Request::RemoveCredential(provider) => {
                write_credential(&home, &outgoing, provider, None)
            }
            Request::Run(_) => unreachable!("run requests handled above"),
        };
        if let Err(error) = result {
            let _ = outgoing.send(Event::Error(redactor.text(format!("{error:#}"))));
        }
    }
}

fn send_home(outgoing: &Sender<Event>, home: &SisuHome, redactor: &Redactor) {
    let event = match home.load_global_config() {
        Ok(mut config) => {
            if let Some(source) = config.default_model_source.as_deref() {
                let valid = ModelSource::from_spec_label(source)
                    .is_ok_and(|source| redactor.check_endpoint(source_endpoint(&source)).is_ok());
                if !valid {
                    config.default_model_source = None;
                }
            }
            redactor.optional(&mut config.default_model_source);
            redactor.optional(&mut config.default_model_name);
            Event::Home(HomeSnapshot {
                root: home.root().to_path_buf(),
                config_path: home.config_path(),
                credentials_path: home.credentials_path(),
                shards_dir: home.shards_dir(),
                config,
            })
        }
        Err(_) => Event::Error("Could not read the global Sisu configuration".into()),
    };
    let _ = outgoing.send(event);
}

fn select_home(
    default_home: &SisuHome,
    path: Option<PathBuf>,
    workspace: Option<&Path>,
) -> Result<SisuHome> {
    let Some(path) = path else {
        default_home.save_desktop_home(None)?;
        return Ok(default_home.clone());
    };
    let home = SisuHome::from_dir(path)?;
    if !home.root().is_absolute() {
        bail!("Choose an absolute path for the Sisu home");
    }
    if let Some(workspace) = workspace {
        check_home_location(&home, workspace)?;
    }
    home.ensure_initialized()
        .context("Could not initialize the selected Sisu home")?;
    let home = SisuHome::from_dir(home.root().canonicalize()?)?;
    default_home.save_desktop_home(Some(&home))?;
    Ok(home)
}

fn save_defaults(
    home: &SisuHome,
    model: Option<ModelConfig>,
    language: Option<Language>,
    redactor: &Redactor,
) -> Result<()> {
    if let Some(model) = &model {
        redactor.check_endpoint(source_endpoint(&model.source))?;
    }
    update_home_config(home, |config| {
        config.default_language = language;
        config.default_model_source = model.as_ref().map(|model| model.source.spec_label());
        config.default_model_name = model.map(|model| model.model_name);
    })
}

fn update_home_config(home: &SisuHome, update: impl FnOnce(&mut GlobalConfig)) -> Result<()> {
    home.ensure_initialized()
        .map_err(|_| anyhow::anyhow!("Could not initialize the global Sisu home"))?;
    let _guard = lock_file(&home.root().join("config.lock"))?;
    let mut config = home.load_global_config()?;
    update(&mut config);
    home.save_global_config(&config)?;
    Ok(())
}

fn source_endpoint(source: &ModelSource) -> Option<&str> {
    match source {
        ModelSource::Local { base_url, .. } | ModelSource::Api { base_url, .. } => {
            base_url.as_deref()
        }
    }
}

fn check_home_location(home: &SisuHome, root: &Path) -> Result<()> {
    let home_path = home
        .root()
        .canonicalize()
        .unwrap_or_else(|_| home.root().to_owned());
    if home_path.starts_with(root) {
        bail!("Choose a Sisu home outside the workspace to keep credentials out of project files");
    }
    Ok(())
}

fn create_workspace(
    request: CreateRequest,
    home: &SisuHome,
    redactor: &Redactor,
) -> Result<(WorkspaceSnapshot, Vec<String>)> {
    let parent = canonical_workspace(&request.parent)?;
    let location = ProjectLocation::new(parent, request.name)?;
    let root = location.project_path();
    check_home_location(home, &root)?;
    if let Some(model) = &request.model {
        redactor.check_endpoint(source_endpoint(&model.source))?;
    }
    let mut language =
        LanguageConfig::new(request.language).with_optional_framework(request.framework);
    if let Some(commands) = request.verify_cmds {
        language = language.with_verify_commands(commands);
    }

    fs::create_dir(&root).with_context(|| {
        format!(
            "Could not create a new workspace folder at {}",
            root.display()
        )
    })?;
    let dir = root.join(".sisu");
    fs::create_dir(&dir).context("Could not create workspace state directory")?;
    let _guard = lock_file(&dir.join("workspace.lock"))?;
    let report = SisuSpec::initialize_workspace_without_goal(
        &location,
        &language,
        request.model.as_ref(),
        home,
        request.shards_dir.as_deref(),
    )
    .with_context(|| format!("Could not finish workspace setup at {}", root.display()))?;
    let snapshot = inspect_workspace(&root, home, redactor)?;
    let steps = report
        .executed_steps
        .into_iter()
        .map(|step| redactor.text(step))
        .collect();
    Ok((snapshot, steps))
}

fn send_providers(outgoing: &Sender<Event>, home: &SisuHome) {
    let event = match home.provider_statuses() {
        Ok(providers) => Event::Providers(providers),
        Err(_) => Event::Error("Could not read the global Sisu credential store".into()),
    };
    let _ = outgoing.send(event);
}

fn write_credential(
    home: &SisuHome,
    outgoing: &Sender<Event>,
    provider: ApiProvider,
    credential: Option<(String, Option<String>)>,
) -> Result<()> {
    home.ensure_initialized()
        .map_err(|_| anyhow::anyhow!("Could not initialize the global Sisu credential store"))?;
    let _guard = lock_file(&home.root().join("credentials.lock"))?;
    let message = if let Some((key, base_url)) = credential {
        home.set_api_key(provider, key, base_url)
            .map_err(|_| anyhow::anyhow!("Could not save credentials for {provider}"))?;
        format!("Saved credential for {provider}")
    } else {
        let removed = home
            .remove_api_key(provider)
            .map_err(|_| anyhow::anyhow!("Could not remove credentials for {provider}"))?;
        if removed {
            format!("Removed stored credential for {provider}")
        } else {
            format!("No stored credential for {provider}")
        }
    };
    send_providers(outgoing, home);
    let _ = outgoing.send(Event::Message(message));
    Ok(())
}

async fn run(
    request: RunRequest,
    home: &SisuHome,
    cancel: &AtomicBool,
    outgoing: &Sender<Event>,
    redactor: &Redactor,
) -> Result<bool> {
    if cancel.load(Ordering::Acquire) {
        return Err(ExecutionCancelled.into());
    }
    let root = canonical_workspace(&request.root)?;
    check_home_location(home, &root)?;
    let sisu_dir = root.join(".sisu");
    reject_symlink(&sisu_dir)?;
    fs::create_dir_all(&sisu_dir).context("Could not create workspace state directory")?;
    let _guard = lock_file(&sisu_dir.join("workspace.lock"))?;
    let shadow = ShadowGit::new(&root);
    reject_symlink(shadow.git_dir())?;
    if request.mode == ExecutionMode::Build && shadow.exists() && !shadow_clean(&root, &shadow)? {
        bail!(
            "The workspace has changes outside its last Sisu snapshot. Preserve them before running again."
        );
    }
    if cancel.load(Ordering::Acquire) {
        return Err(ExecutionCancelled.into());
    }

    if let Some(model) = &request.model {
        redactor.check_endpoint(source_endpoint(&model.source))?;
    }
    let options = request.options.clone();
    let (spec, plan_spec) = if request.mode == ExecutionMode::Plan {
        let (spec, record) = prepare_plan(&root, request, home, redactor)?;
        (spec, Some(record))
    } else {
        let loaded = SisuSpec::load_workspace_with_home(
            &root,
            LoadOverrides {
                model: request.model,
                language: request.language,
                framework: request.framework,
                shards_dir: request.shards_dir,
                mode: Some(ExecutionMode::Build),
                user_prompt: Some(request.prompt),
                verify_cmds: request.verify_cmds,
                ..LoadOverrides::default()
            },
            home,
        )?;
        (loaded.spec, None)
    };
    if cancel.load(Ordering::Acquire) {
        return Err(ExecutionCancelled.into());
    }
    let llm: Box<dyn ExecutionLlm> = match options.scripted_llm.as_deref() {
        Some(path) => Box::new(FileScriptedLlm::from_json_file(path)?),
        None => {
            redactor.check_endpoint(source_endpoint(&spec.model.source))?;
            // Invalid credential TOML can appear in the client error chain.
            Box::new(
                RigLlmClient::from_spec(&spec, home)
                    .map_err(|error| anyhow::anyhow!(redactor.text(error.to_string())))?,
            )
        }
    };
    for path in [sisu_dir.join("sisu.db"), sisu_dir.join("search_index")] {
        reject_symlink(&path)?;
    }
    let search = SisuSearchEngine::open_workspace(&root)?;
    let (judge, judge_llm) = if plan_spec.is_some() || !options.judge {
        (JudgeConfig::disabled(), None)
    } else {
        if let Some(model) = &options.judge_model {
            redactor.check_endpoint(source_endpoint(&model.source))?;
        }
        let mut judge = match options.judge_model {
            Some(model) => JudgeConfig::enabled_with_model(model, options.judge_prompt),
            None => JudgeConfig::enabled_reusing_primary(options.judge_prompt),
        };
        judge.enforce_target_files = !options.allow_untargeted_edits;
        let llm: Option<Box<dyn ExecutionLlm>> = match options.scripted_judge_llm.as_deref() {
            Some(path) => Some(Box::new(FileScriptedLlm::from_json_file(path)?)),
            None => judge
                .build_separate_client(home)
                .map_err(|error| anyhow::anyhow!(redactor.text(error.to_string())))?
                .map(|client| Box::new(client) as Box<dyn ExecutionLlm>),
        };
        (judge, llm)
    };
    let runner = ExecutionRunner::new(ExecutionConfig {
        plan: PlanConfig {
            max_milestones: options.max_milestones,
            ..PlanConfig::default()
        },
        repair: RepairConfig {
            max_retries: options.max_retries,
            ..RepairConfig::default()
        },
        judge,
        enforce_target_files: !options.allow_untargeted_edits,
        stop_on_milestone_failure: !options.continue_on_failure,
    });
    let observe = |event| {
        if let ExecutionEvent::Retrieval { log_ids, .. } = &event {
            if let Ok(mut rows) = search.db().list_rerank_logs(None, RETRIEVAL_LIMIT) {
                rows.retain(|row| log_ids.contains(&row.id));
                redactor.retrieval(&mut rows);
                if !rows.is_empty() {
                    let _ = outgoing.send(Event::Telemetry(rows));
                }
            }
        }
        let _ = outgoing.send(Event::Progress(Box::new(redactor.event(event))));
    };
    if let Some(plan_spec) = plan_spec {
        runner
            .plan_observed(&root, &plan_spec, &search, llm.as_ref(), cancel, &observe)
            .await?;
        Ok(true)
    } else {
        let report = runner
            .run_observed(
                &root,
                &spec.language,
                &search,
                llm.as_ref(),
                judge_llm.as_deref(),
                cancel,
                &observe,
            )
            .await?;
        Ok(report.all_passed)
    }
}

fn prepare_plan(
    root: &Path,
    request: RunRequest,
    home: &SisuHome,
    redactor: &Redactor,
) -> Result<(SisuSpec, WorkspaceSpec)> {
    let saved = has_sisu_spec(root)
        .then(|| load_workspace_spec(root))
        .transpose()?;
    let language = request
        .language
        .or_else(|| saved.as_ref().map(|record| record.language))
        .or_else(|| detect_language(root))
        .context("Select a language in Settings before planning this workspace")?;
    let framework = match request.framework {
        Some(framework) => Some(framework),
        None => saved
            .as_ref()
            .map(WorkspaceSpec::framework_spec)
            .transpose()?
            .flatten(),
    };
    let mut language = LanguageConfig::new(language).with_optional_framework(framework);
    if let Some(commands) = request
        .verify_cmds
        .or_else(|| saved.as_ref().map(WorkspaceSpec::effective_verify_cmds))
    {
        language = language.with_verify_commands(commands);
    }
    let model = match request.model {
        Some(model) => model,
        None => {
            let saved = saved
                .as_ref()
                .filter(|record| !record.model_name.is_empty() && !record.model_source.is_empty())
                .context("Choose a provider and model before planning")?;
            ModelConfig::new(
                ModelSource::from_spec_label(&saved.model_source)?,
                &saved.model_name,
            )?
        }
    };
    redactor.check_endpoint(source_endpoint(&model.source))?;
    let spec = SisuSpec::new(
        ProjectLocation::from_existing_dir(root)?,
        model,
        language,
        ModeConfig::new(ExecutionMode::Plan, request.prompt)?,
    );
    let mut record = WorkspaceSpec::from_spec(&spec);
    if let Some(saved) = saved {
        record.locked_paths = saved.locked_paths;
    }
    // Prepare search metadata only. Plan does not run workspace installers or write project files.
    reject_symlink(&root.join(".sisu/shards"))?;
    let dirs = home.shard_search_dirs(request.shards_dir.as_deref());
    if let Some(framework) = spec.language.framework.as_ref() {
        ensure_project_shard(root, record.language, Some(framework), &dirs)?;
    } else {
        let (matches, _) = ensure_detected_project_shards(
            root,
            record.language,
            &spec.language.detect_dependencies(root),
            &dirs,
        )?;
        record.active_shard_ids = matches
            .iter()
            .filter_map(|status| status.outcome.matched_shard_id())
            .map(str::to_owned)
            .collect();
        record.active_shard_ids.sort();
        record.active_shard_ids.dedup();
    }
    Ok((spec, record))
}

fn canonical_workspace(path: &Path) -> Result<PathBuf> {
    let path = path
        .canonicalize()
        .with_context(|| format!("Could not open workspace {}", path.display()))?;
    if !path.is_dir() {
        bail!("Workspace must be a directory: {}", path.display())
    }
    Ok(path)
}

fn lock_file(path: &Path) -> Result<File> {
    reject_symlink(path)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("Could not open lock at {}", path.display()))?;
    file.try_lock()
        .with_context(|| format!("Another Sisu operation holds {}", path.display()))?;
    Ok(file)
}

fn reject_symlink(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            bail!(
                "The managed Sisu path is a symbolic link: {}",
                path.display()
            );
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("Could not inspect {}", path.display())),
    }
}

fn inspect_workspace(
    root: &Path,
    home: &SisuHome,
    redactor: &Redactor,
) -> Result<WorkspaceSnapshot> {
    let root = canonical_workspace(root)?;
    let mut spec = has_sisu_spec(&root)
        .then(|| load_workspace_spec(&root))
        .transpose()?;
    let mut state = load_workspace_state(&root)?;
    let language = spec
        .as_ref()
        .map(|spec| spec.language)
        .or_else(|| detect_language(&root));
    let active_shards = spec
        .as_ref()
        .map(|spec| {
            if spec.active_shard_ids.is_empty() {
                spec.shard_id.iter().cloned().collect()
            } else {
                spec.active_shard_ids.clone()
            }
        })
        .unwrap_or_default();

    let mut warnings = Vec::new();
    let search_dirs = home.shard_search_dirs(None);
    let (shards, dependencies) = language.map_or_else(
        || (Vec::new(), Vec::new()),
        |language| {
            let deps = detect_dependencies(&root, language);
            (
                discover_available_shards(language, &search_dirs, Some(&root)),
                match_dependencies_to_shards(&root, language, &deps, &search_dirs),
            )
        },
    );
    let shadow = ShadowGit::new(&root);
    let (clean, history) = if shadow.exists() {
        let clean = inspection_part(
            shadow_clean(&root, &shadow).map(Some),
            &mut warnings,
            redactor,
        );
        let history = inspection_part(
            read_history(&root, &shadow, redactor),
            &mut warnings,
            redactor,
        );
        (clean, history)
    } else {
        (None, Vec::new())
    };
    let db_path = root.join(".sisu/sisu.db");
    let mut retrieval = if db_path.is_file() {
        inspection_part(
            SearchDb::open_read_only(&db_path)
                .and_then(|db| db.list_rerank_logs(None, RETRIEVAL_LIMIT)),
            &mut warnings,
            redactor,
        )
    } else {
        Vec::new()
    };
    let providers = inspection_part(
        home.provider_statuses()
            .map_err(|_| anyhow::anyhow!("Could not read the global Sisu credential store")),
        &mut warnings,
        redactor,
    );
    redactor.retrieval(&mut retrieval);
    redactor.state(&mut state);
    if let Some(spec) = &mut spec {
        redactor.field(&mut spec.goal);
        redactor.field(&mut spec.model_source);
        redactor.field(&mut spec.model_name);
        redactor.field(&mut spec.verify_cmd);
        redactor.list(&mut spec.verify_cmds);
    }
    Ok(WorkspaceSnapshot {
        root,
        spec,
        state,
        language,
        clean,
        history,
        retrieval,
        shards,
        active_shards,
        dependencies,
        providers,
        warnings,
    })
}

fn inspection_part<T: Default>(
    result: Result<T>,
    warnings: &mut Vec<String>,
    redactor: &Redactor,
) -> T {
    match result {
        Ok(value) => value,
        Err(error) => {
            warnings.push(redactor.text(error.to_string()));
            T::default()
        }
    }
}

fn git(root: &Path, shadow: &ShadowGit, args: &[&str], max_bytes: usize) -> Result<String> {
    let mut child = Command::new("git")
        .current_dir(root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .args(["--no-pager", "--no-optional-locks", "--git-dir"])
        .arg(shadow.git_dir())
        .arg("--work-tree")
        .arg(root)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("Could not launch Git to read shadow history")?;
    let mut bytes = Vec::new();
    let read = child
        .stdout
        .take()
        .expect("Git stdout is piped")
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes);
    let truncated = bytes.len() > max_bytes;
    if truncated || read.is_err() {
        let _ = child.kill();
    }
    let status = child.wait().context("Could not wait for Git")?;
    read.context("Could not read Git output")?;
    if !status.success() && !truncated {
        bail!("Git could not read shadow history ({status})")
    }
    let mut output = String::from_utf8_lossy(&bytes).into_owned();
    if truncated {
        cap(&mut output, max_bytes);
    }
    Ok(output)
}

fn shadow_clean(root: &Path, shadow: &ShadowGit) -> Result<bool> {
    git(root, shadow, &["status", "--porcelain"], 1024).map(|status| status.is_empty())
}

fn read_history(root: &Path, shadow: &ShadowGit, redactor: &Redactor) -> Result<Vec<HistoryEntry>> {
    let count = format!("--max-count={HISTORY_LIMIT}");
    let log = git(
        root,
        shadow,
        &["log", &count, "--format=%H%x00%P%x00%cI%x00%s"],
        MAX_PATCH_BYTES,
    )?;
    Ok(log
        .lines()
        .filter_map(|line| {
            let mut fields = line.splitn(4, '\0');
            Some(HistoryEntry {
                commit: fields.next()?.to_owned(),
                base: fields
                    .next()?
                    .split_ascii_whitespace()
                    .next()
                    .map(str::to_owned),
                timestamp: fields.next()?.to_owned(),
                subject: redactor.text(fields.next()?.to_owned()),
            })
        })
        .collect())
}

fn read_diff(root: &Path, commit: &str) -> Result<String> {
    if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("Select a valid commit from shadow history")
    }
    let root = canonical_workspace(root)?;
    let shadow = ShadowGit::new(&root);
    git(
        &root,
        &shadow,
        &[
            "show",
            "--format=",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            commit,
            "--",
        ],
        MAX_PATCH_BYTES,
    )
}

fn pack_shard(home: &SisuHome, input: &Path, output: Option<PathBuf>) -> Result<String> {
    let output = match output {
        Some(path) => path,
        None => {
            let records = load_jsonl_file(input)?;
            let first = records.first().context("The JSONL pack is empty")?;
            home.ensure_initialized()
                .map_err(|_| anyhow::anyhow!("Could not initialize the global Sisu home"))?;
            home.shards_dir().join(format!("{}.tar.zst", first.pack_id))
        }
    };
    if output.exists() {
        bail!("A shard already exists at {}", output.display());
    }
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent).context("Could not create the shard output directory")?;
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let staging = parent.join(format!(".sisu-pack-{}-{nonce}", std::process::id()));
    fs::create_dir(&staging).context("Could not stage shard archive")?;
    let temporary = staging.join("archive.tar.zst");
    let result = (|| {
        let meta = build_shard_archive_from_jsonl(input, &temporary)?;
        File::open(&temporary)?.sync_all()?;
        // Publish in one filesystem operation without overwriting an existing archive.
        fs::hard_link(&temporary, &output)
            .with_context(|| format!("Could not publish archive {}", output.display()))?;
        Ok(format!(
            "Packed {} · {} records · {}",
            meta.pack_id,
            meta.record_count,
            output.display()
        ))
    })();
    let _ = fs::remove_dir_all(&staging);
    result
}

/// Redact configured secrets before data crosses the worker/UI boundary and cap large detail.
struct Redactor {
    keys: Vec<String>,
}

impl Redactor {
    fn new(home: &SisuHome, request: Option<&Request>) -> Self {
        let store = home.load_credentials().ok();
        let mut keys = Vec::new();
        for provider in ApiProvider::ALL {
            keys.extend(std::env::var(provider.api_key_env()).ok());
            keys.extend(store.as_ref().and_then(|store| store.api_key_for(provider)));
        }
        keys.extend(std::env::var("OLLAMA_API_KEY").ok());
        keys.extend(std::env::var("LLAMACPP_API_KEY").ok());
        let mut add_model_key = |model: Option<&ModelConfig>| {
            if let Some(ModelSource::Api {
                api_key: Some(key), ..
            }) = model.map(|model| &model.source)
            {
                keys.push(key.clone());
            }
        };
        match request {
            Some(Request::Run(request)) => {
                add_model_key(request.model.as_ref());
                add_model_key(request.options.judge_model.as_ref());
            }
            Some(
                Request::Create(CreateRequest { model, .. }) | Request::SaveDefaults { model, .. },
            ) => {
                add_model_key(model.as_ref());
            }
            Some(Request::SaveCredential { key, .. }) => keys.push(key.clone()),
            _ => {}
        }
        for key in &mut keys {
            *key = key.trim().to_owned();
        }
        keys.retain(|key| !key.is_empty());
        keys.sort_by(|left, right| right.len().cmp(&left.len()).then_with(|| left.cmp(right)));
        keys.dedup();
        Self { keys }
    }

    fn check_endpoint(&self, endpoint: Option<&str>) -> Result<()> {
        if let Some(endpoint) = endpoint {
            let authority = endpoint
                .split_once("://")
                .map(|(_, rest)| rest.split(['/', '?', '#']).next().unwrap_or_default());
            if authority.is_some_and(|authority| authority.contains('@'))
                || self
                    .keys
                    .iter()
                    .any(|key| key.len() >= 4 && endpoint.contains(key))
            {
                bail!(
                    "Enter credentials in the API-key field. The endpoint must contain only the server URL."
                );
            }
        }
        Ok(())
    }

    fn redact(&self, mut value: String, limit: usize) -> String {
        for key in &self.keys {
            if value.contains(key) {
                value = value.replace(key, "[redacted]");
            }
        }
        cap(&mut value, limit);
        value
    }

    fn text(&self, value: String) -> String {
        self.redact(value, MAX_DETAIL_BYTES)
    }

    fn patch(&self, value: String) -> String {
        self.redact(value, MAX_PATCH_BYTES)
    }

    fn field(&self, value: &mut String) {
        *value = self.text(std::mem::take(value));
    }

    fn optional(&self, value: &mut Option<String>) {
        if let Some(value) = value {
            self.field(value);
        }
    }

    fn list(&self, values: &mut [String]) {
        for value in values {
            self.field(value);
        }
    }

    fn retrieval(&self, rows: &mut [RerankLogRecord]) {
        for row in rows {
            self.field(&mut row.query);
            self.field(&mut row.pack_id);
            self.list(&mut row.candidate_ids);
            self.list(&mut row.selected_ids);
        }
    }

    fn state(&self, state: &mut WorkspaceState) {
        self.list(&mut state.completed_steps);
        self.optional(&mut state.current_milestone);
        self.optional(&mut state.last_error);
        for milestone in &mut state.milestones {
            self.field(&mut milestone.id);
            self.field(&mut milestone.title);
            self.optional(&mut milestone.last_error);
            for repair in &mut milestone.repair_diagnostics {
                self.optional(&mut repair.parse_error);
                self.list(&mut repair.gate_failures);
            }
        }
    }

    fn milestone(&self, milestone: &mut PlannedMilestone) {
        self.field(&mut milestone.id);
        self.field(&mut milestone.title);
        self.field(&mut milestone.description);
        self.list(&mut milestone.target_files);
        self.list(&mut milestone.expected_symbols);
        self.list(&mut milestone.shard_index_ids);
    }

    fn verifier(&self, result: &mut CommandCheckResult) {
        self.field(&mut result.command);
        self.field(&mut result.stdout);
        self.field(&mut result.stderr);
    }

    fn check(&self, report: &mut CheckReport) {
        self.field(&mut report.milestone_id);
        self.list(&mut report.changed_files);
        self.field(&mut report.combined_stderr);
        self.field(&mut report.combined_stdout);
        for verified in &mut report.verified_symbols {
            self.field(&mut verified.file);
            self.field(&mut verified.symbol);
        }
        for result in &mut report.command_results {
            self.verifier(result);
        }
        for failure in &mut report.failures {
            match failure {
                MilestoneGateFailure::EmptyDiff { .. } => {}
                MilestoneGateFailure::MissingTargetFile { file } => self.field(file),
                MilestoneGateFailure::SyntaxError { file, message, .. } => {
                    self.field(file);
                    self.field(message);
                }
                MilestoneGateFailure::MissingOrStubSymbol {
                    symbol,
                    target_files,
                    reason,
                } => {
                    self.field(symbol);
                    self.list(target_files);
                    self.field(reason);
                }
                MilestoneGateFailure::CommandFailed {
                    command,
                    stdout,
                    stderr,
                    ..
                } => {
                    self.field(command);
                    self.field(stdout);
                    self.field(stderr);
                }
            }
        }
    }

    fn repair(&self, attempt: &mut RepairAttemptRecord) {
        self.field(&mut attempt.repair_query);
        self.optional(&mut attempt.parse_error);
        self.list(&mut attempt.gate_failure_reasons);
        for error in &mut attempt.parsed_errors {
            self.field(&mut error.error_type);
            self.optional(&mut error.code);
            self.optional(&mut error.file);
            self.optional(&mut error.symbol);
            self.field(&mut error.message);
            self.list(&mut error.detail_tokens);
        }
        // The extracted source belongs to model context. Its scope is already reported separately.
        attempt.ast_slice = None;
    }

    fn judge(&self, verdict: &mut JudgeVerdict) {
        self.list(&mut verdict.issues);
        self.optional(&mut verdict.suggested_revision);
    }

    fn event(&self, mut event: ExecutionEvent) -> ExecutionEvent {
        match &mut event {
            ExecutionEvent::PlanStarted => {}
            ExecutionEvent::PlanReady(plan) => {
                self.field(&mut plan.goal);
                for milestone in &mut plan.milestones {
                    self.milestone(milestone);
                }
                for hit in &mut plan.retrieved_plan_hits {
                    self.field(&mut hit.index_id);
                    self.field(&mut hit.symbol);
                    self.field(&mut hit.desc);
                    self.field(&mut hit.helper);
                }
            }
            ExecutionEvent::MilestoneStarted { milestone, .. } => self.milestone(milestone),
            ExecutionEvent::PhaseStarted { milestone_id, .. }
            | ExecutionEvent::RepairStarted { milestone_id, .. }
            | ExecutionEvent::RolledBack { milestone_id, .. } => self.field(milestone_id),
            ExecutionEvent::Retrieval { milestone_id, .. } => self.optional(milestone_id),
            ExecutionEvent::VerifierFinished {
                milestone_id,
                result,
                ..
            } => {
                self.field(milestone_id);
                self.verifier(result);
            }
            ExecutionEvent::CheckFinished {
                milestone_id,
                report,
            } => {
                self.field(milestone_id);
                self.check(report);
            }
            ExecutionEvent::RepairFinished {
                milestone_id,
                attempt,
            } => {
                self.field(milestone_id);
                self.repair(attempt);
            }
            ExecutionEvent::JudgeFinished {
                milestone_id,
                outcome,
            } => {
                self.field(milestone_id);
                self.judge(&mut outcome.initial_verdict);
                self.judge(&mut outcome.final_verdict);
                if let Some(check) = &mut outcome.revised_check {
                    self.check(check);
                }
            }
            ExecutionEvent::MilestoneFinished {
                milestone_id,
                patch,
                ..
            } => {
                self.field(milestone_id);
                if let Some(patch) = patch {
                    *patch = self.patch(std::mem::take(patch));
                }
            }
        }
        event
    }
}

fn cap(value: &mut String, limit: usize) {
    if value.len() > limit {
        value.truncate(value.floor_char_boundary(limit));
        value.push_str("\n[Output truncated]");
    }
}
