mod input;
mod timeline;
mod view;
mod worker;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::mpsc::TryRecvError;
use std::time::Duration;

use anyhow::{Result, bail};
use gpui::{
    App, Bounds, Context, Entity, Focusable, KeyBinding, PathPromptOptions, Render, ScrollHandle,
    SharedString, TitlebarOptions, Window, WindowBounds, WindowOptions, actions, prelude::*, px,
    size,
};
use sisu::sisu_search::RerankLogRecord;
use sisu::sisu_specs::{
    ApiProvider, ExecutionMode, FrameworkSpec, GlobalConfig, Language, LanguageConfig,
    LocalProvider, ModelConfig, ModelSource, ProviderAuthStatus,
};

use crate::input::TextInput;
use crate::timeline::RunTimeline;
use crate::worker::{
    CreateRequest, Event, HomeSnapshot, Request, RunOptions, RunRequest, Worker, WorkspaceSnapshot,
};

actions!(sisu_ui, [RunPrompt, ClosePanel, FocusNext, FocusPrevious]);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Panel {
    Create,
    History,
    Settings,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Provider {
    Local(LocalProvider),
    Api(ApiProvider),
}

impl Provider {
    fn name(self) -> String {
        match self {
            Self::Local(provider) => provider.to_string(),
            Self::Api(provider) => provider.to_string(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Activity {
    Idle,
    Running,
    Stopping,
}

#[derive(Clone, Copy)]
enum PathChoice {
    Workspace,
    WorkspaceParent,
    SisuHome,
    ShardPack,
}

struct WorkspaceCreation {
    name: Entity<TextInput>,
    parent: Option<PathBuf>,
    language: Language,
    framework: Entity<TextInput>,
    verifiers: Entity<TextInput>,
}

struct Settings {
    provider: Option<Provider>,
    language: Option<Language>,
    model: Entity<TextInput>,
    endpoint: Entity<TextInput>,
    key: Entity<TextInput>,
    verifiers: Entity<TextInput>,
    temperature: Entity<TextInput>,
    max_tokens: Entity<TextInput>,
    num_ctx: Entity<TextInput>,
    max_milestones: Entity<TextInput>,
    max_retries: Entity<TextInput>,
    framework: Entity<TextInput>,
    extra_shards_dir: Entity<TextInput>,
    shard_output: Entity<TextInput>,
    judge_prompt: Entity<TextInput>,
    judge_source: Entity<TextInput>,
    judge_model: Entity<TextInput>,
    judge_endpoint: Entity<TextInput>,
    scripted_llm: Entity<TextInput>,
    scripted_judge_llm: Entity<TextInput>,
    options: RunOptions,
}

impl Settings {
    fn new(cx: &mut App) -> Self {
        Self {
            provider: None,
            language: None,
            model: cx.new(|cx| TextInput::new(cx, "Model name", false, false)),
            endpoint: cx.new(|cx| TextInput::new(cx, "Endpoint URL", false, false)),
            key: cx.new(|cx| TextInput::new(cx, "API key", false, true)),
            verifiers: cx.new(|cx| TextInput::new(cx, "One command per line", true, false)),
            temperature: cx.new(|cx| TextInput::new(cx, "Provider default", false, false)),
            max_tokens: cx.new(|cx| TextInput::new(cx, "Phase defaults", false, false)),
            num_ctx: cx.new(|cx| TextInput::new(cx, "8192", false, false)),
            max_milestones: cx.new(|cx| TextInput::new(cx, "8", false, false)),
            max_retries: cx.new(|cx| TextInput::new(cx, "3", false, false)),
            framework: cx.new(|cx| TextInput::new(cx, "name@version", false, false)),
            extra_shards_dir: cx.new(|cx| TextInput::new(cx, "Directory path", false, false)),
            shard_output: cx.new(|cx| TextInput::new(cx, "Archive path", false, false)),
            judge_prompt: cx.new(|cx| TextInput::new(cx, "Review instructions", true, false)),
            judge_source: cx
                .new(|cx| TextInput::new(cx, "api:provider or local:provider", false, false)),
            judge_model: cx.new(|cx| TextInput::new(cx, "Judge model name", false, false)),
            judge_endpoint: cx.new(|cx| TextInput::new(cx, "Endpoint URL", false, false)),
            scripted_llm: cx.new(|cx| TextInput::new(cx, "Path to JSON file", false, false)),
            scripted_judge_llm: cx.new(|cx| TextInput::new(cx, "Path to JSON file", false, false)),
            options: RunOptions::default(),
        }
    }

    fn apply_home_defaults(&mut self, config: &GlobalConfig, cx: &mut App) {
        self.set_model_fields(
            config.default_model_source.as_deref(),
            config.default_model_name.as_deref(),
            cx,
        );
    }

    fn set_model_fields(&mut self, source: Option<&str>, model: Option<&str>, cx: &mut App) {
        let (provider, endpoint) =
            match source.and_then(|source| ModelSource::from_spec_label(source).ok()) {
                Some(ModelSource::Local { provider, base_url }) => {
                    (Some(Provider::Local(provider)), base_url)
                }
                Some(ModelSource::Api {
                    provider, base_url, ..
                }) => (Some(Provider::Api(provider)), base_url),
                None => (None, None),
            };
        self.provider = provider;
        let model = model.unwrap_or_default().to_owned();
        self.model
            .update(cx, |input, cx| input.set_value(model, cx));
        self.endpoint.update(cx, |input, cx| {
            input.set_value(endpoint.unwrap_or_default(), cx)
        });
        self.key
            .update(cx, |input, cx| input.set_value(String::new(), cx));
    }

    fn apply_workspace(&mut self, workspace: &WorkspaceSnapshot, cx: &mut App) {
        let spec = workspace.spec.as_ref();
        self.language = spec.map(|spec| spec.language);
        self.set_model_fields(
            spec.map(|spec| spec.model_source.as_str()),
            spec.map(|spec| spec.model_name.as_str()),
            cx,
        );
        self.verifiers.update(cx, |input, cx| {
            input.set_value(
                spec.map(|spec| spec.effective_verify_cmds().join("\n"))
                    .unwrap_or_default(),
                cx,
            );
        });
        self.framework.update(cx, |input, cx| {
            let framework = spec
                .and_then(|spec| spec.framework.as_ref().zip(spec.framework_version.as_ref()))
                .map(|(name, version)| format!("{name}@{version}"))
                .unwrap_or_default();
            input.set_value(framework, cx);
        });
    }

    fn verifier_override(&self, cx: &App) -> Option<Vec<String>> {
        verification_commands(self.verifiers.read(cx).value())
    }

    fn model_selection(&self, cx: &App) -> Result<Option<ModelConfig>> {
        let Some((provider, model_name)) = self.provider.zip(nonempty(self.model.read(cx).value()))
        else {
            return Ok(None);
        };
        let base_url = nonempty(self.endpoint.read(cx).value());
        let source = match provider {
            Provider::Local(provider) => ModelSource::Local { provider, base_url },
            Provider::Api(provider) => ModelSource::Api {
                provider,
                base_url,
                api_key: None,
            },
        };
        Ok(Some(ModelConfig::new(source, model_name)?))
    }

    fn model_config(&self, cx: &App) -> Result<Option<ModelConfig>> {
        let Some(model) = self.model_selection(cx)? else {
            return Ok(None);
        };
        let temperature = number::<f64>(&self.temperature, "temperature", cx)?;
        if temperature.is_some_and(|value| !value.is_finite() || value < 0.0) {
            bail!("Temperature must be a finite, non-negative number.");
        }
        let use_num_ctx = self.provider == Some(Provider::Local(LocalProvider::Ollama));
        Ok(Some(
            model
                .with_temperature(temperature)
                .with_max_tokens(number(&self.max_tokens, "output token limit", cx)?)
                .with_num_ctx(if use_num_ctx {
                    number(&self.num_ctx, "Ollama context size", cx)?
                } else {
                    None
                }),
        ))
    }

    fn framework_override(&self, cx: &App) -> Result<Option<FrameworkSpec>> {
        nonempty(self.framework.read(cx).value())
            .map(|framework| FrameworkSpec::parse(&framework))
            .transpose()
    }

    fn shards_dir(&self, cx: &App) -> Option<PathBuf> {
        input_path(&self.extra_shards_dir, cx)
    }

    fn judge_model_config(&self, cx: &App) -> Result<Option<ModelConfig>> {
        let source = nonempty(self.judge_source.read(cx).value());
        let name = nonempty(self.judge_model.read(cx).value());
        let endpoint = nonempty(self.judge_endpoint.read(cx).value());
        if source.is_none() && name.is_none() && endpoint.is_none() {
            return Ok(None);
        }
        let (Some(source), Some(name)) = (source, name) else {
            bail!(
                "Enter a Judge source and model name, or leave them blank to reuse the run model."
            );
        };
        let mut source = ModelSource::from_spec_label(&source)?;
        if let Some(endpoint) = endpoint {
            match &mut source {
                ModelSource::Local { base_url, .. } | ModelSource::Api { base_url, .. } => {
                    *base_url = Some(endpoint)
                }
            }
        }
        Ok(Some(ModelConfig::new(source, name)?))
    }

    fn run_request(
        &self,
        root: PathBuf,
        prompt: String,
        mode: ExecutionMode,
        model: ModelConfig,
        cx: &App,
    ) -> Result<RunRequest> {
        let mut options = self.options.clone();
        options.max_milestones = number(&self.max_milestones, "milestone limit", cx)?.unwrap_or(8);
        options.scripted_llm = input_path(&self.scripted_llm, cx);
        if mode == ExecutionMode::Build {
            options.max_retries = number(&self.max_retries, "repair limit", cx)?.unwrap_or(3);
            if options.judge {
                options.judge_prompt = nonempty(self.judge_prompt.read(cx).value());
                options.scripted_judge_llm = input_path(&self.scripted_judge_llm, cx);
                if options.scripted_judge_llm.is_none() {
                    options.judge_model = self.judge_model_config(cx)?;
                }
            }
        }
        if options.max_milestones == 0 {
            bail!("The milestone limit must be at least one.");
        }
        Ok(RunRequest {
            root,
            prompt,
            mode,
            model: Some(model),
            language: self.language,
            verify_cmds: self.verifier_override(cx),
            framework: self.framework_override(cx)?,
            shards_dir: self.shards_dir(cx),
            options,
        })
    }
}

fn nonempty(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn input_path(input: &Entity<TextInput>, cx: &App) -> Option<PathBuf> {
    nonempty(input.read(cx).value()).map(PathBuf::from)
}

fn verification_commands(value: &str) -> Option<Vec<String>> {
    let commands: Vec<String> = value
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    (!commands.is_empty()).then_some(commands)
}

fn number<T: FromStr>(input: &Entity<TextInput>, name: &str, cx: &App) -> Result<Option<T>> {
    let value = input.read(cx).value().trim();
    if value.is_empty() {
        return Ok(None);
    }
    value
        .parse()
        .map(Some)
        .map_err(|_| anyhow::anyhow!("Enter a valid {name}."))
}

struct SisuApp {
    worker: Worker,
    workspace: Option<Box<WorkspaceSnapshot>>,
    workspace_creation: WorkspaceCreation,
    creating: bool,
    home: Option<HomeSnapshot>,
    home_install_dir: Entity<TextInput>,
    home_shard_paths: Entity<TextInput>,
    providers: Vec<ProviderAuthStatus>,
    telemetry: BTreeMap<i64, RerankLogRecord>,
    prompt: Entity<TextInput>,
    settings: Settings,
    panel: Option<Panel>,
    history_diff: Option<(String, Option<String>)>,
    timeline: RunTimeline,
    timeline_scroll: ScrollHandle,
    setup_steps: Vec<String>,
    setup_open: bool,
    mode: ExecutionMode,
    activity: Activity,
    busy: bool,
    close_after_run: bool,
    notice: Option<(bool, String)>,
    font: SharedString,
    code_font: SharedString,
}

impl SisuApp {
    fn new(
        worker: Worker,
        initial: Option<PathBuf>,
        font: SharedString,
        code_font: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let weak = cx.weak_entity();
        window.on_window_should_close(cx, move |_, cx| {
            weak.update(cx, |app, cx| {
                if app.activity == Activity::Idle {
                    return true;
                }
                app.close_after_run = true;
                app.stop(cx);
                false
            })
            .unwrap_or(true)
        });
        cx.spawn_in(window, async move |weak, cx| {
            let executor = cx.background_executor().clone();
            loop {
                executor.timer(Duration::from_millis(45)).await;
                if weak
                    .update_in(cx, |app, window, cx| app.receive(window, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();

        let settings = Settings::new(cx);
        cx.observe(&settings.verifiers, |_, _, cx| cx.notify())
            .detach();
        let mut app = Self {
            worker,
            workspace: None,
            workspace_creation: WorkspaceCreation {
                name: cx.new(|cx| TextInput::new(cx, "Project name", false, false)),
                parent: None,
                language: Language::Rust,
                framework: cx.new(|cx| TextInput::new(cx, "name@version", false, false)),
                verifiers: cx.new(|cx| TextInput::new(cx, "One command per line", true, false)),
            },
            creating: false,
            home: None,
            home_install_dir: cx
                .new(|cx| TextInput::new(cx, "Installation directory", false, false)),
            home_shard_paths: cx
                .new(|cx| TextInput::new(cx, "One directory per line", true, false)),
            providers: Vec::new(),
            telemetry: BTreeMap::new(),
            prompt: cx.new(|cx| TextInput::new(cx, "Describe the task…", true, false)),
            settings,
            panel: None,
            history_diff: None,
            timeline: RunTimeline::default(),
            timeline_scroll: ScrollHandle::new(),
            setup_steps: Vec::new(),
            setup_open: false,
            mode: ExecutionMode::Build,
            activity: Activity::Idle,
            busy: false,
            close_after_run: false,
            notice: None,
            font,
            code_font,
        };
        if let Some(path) = initial {
            app.submit(Request::Inspect(path), true, cx);
        }
        app
    }

    fn submit(&mut self, request: Request, busy: bool, cx: &mut Context<Self>) -> bool {
        match self.worker.submit(request) {
            Ok(()) => {
                self.notice = None;
                self.busy = busy;
                cx.notify();
                true
            }
            Err(error) => {
                self.notice = Some((true, error.to_string()));
                cx.notify();
                false
            }
        }
    }

    fn receive(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut updated = false;
        let mut timeline_updated = false;
        let follow =
            self.timeline_scroll.max_offset().y + self.timeline_scroll.offset().y < px(80.0);
        for _ in 0..96 {
            let event = match self.worker.try_recv() {
                Ok(event) => event,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if self.activity != Activity::Idle || self.busy {
                        self.activity = Activity::Idle;
                        self.busy = false;
                        self.creating = false;
                        self.notice =
                            Some((true, "The backend worker stopped unexpectedly.".to_owned()));
                        cx.notify();
                    }
                    break;
                }
            };
            updated = true;
            match event {
                Event::Workspace(workspace) => {
                    let changed = self
                        .workspace
                        .as_ref()
                        .is_none_or(|old| old.root != workspace.root);
                    if changed {
                        self.timeline = RunTimeline::default();
                        self.timeline_scroll.set_offset(gpui::point(px(0.), px(0.)));
                        self.history_diff = None;
                        self.telemetry.clear();
                        self.setup_steps.clear();
                        self.setup_open = false;
                        if self.workspace.is_some() || workspace.spec.is_some() {
                            self.settings.apply_workspace(&workspace, cx);
                            if self.settings.provider.is_none()
                                && let Some(home) = &self.home
                            {
                                self.settings.apply_home_defaults(&home.config, cx);
                            }
                        }
                        if let Some(spec) = workspace.spec.as_ref() {
                            self.mode = spec.mode;
                        }
                        let goal = workspace
                            .spec
                            .as_ref()
                            .map(|spec| spec.goal.clone())
                            .unwrap_or_default();
                        self.prompt
                            .update(cx, |input, cx| input.set_value(goal, cx));
                    }
                    self.providers.clone_from(&workspace.providers);
                    for row in &workspace.retrieval {
                        self.telemetry.insert(row.id, row.clone());
                    }
                    self.workspace = Some(workspace);
                    self.busy = false;
                    if self.creating {
                        self.creating = false;
                        for field in [
                            &self.workspace_creation.name,
                            &self.workspace_creation.framework,
                            &self.workspace_creation.verifiers,
                        ] {
                            field.update(cx, |input, cx| input.set_value(String::new(), cx));
                        }
                        if self.panel == Some(Panel::Create) {
                            self.close_panel(window, cx);
                        }
                    }
                }
                Event::Home(home) => {
                    let changed = self.home.as_ref().is_none_or(|old| old.root != home.root);
                    let config_paths_changed = self.home.as_ref().is_none_or(|old| {
                        old.config.install_dir != home.config.install_dir
                            || old.config.shard_search_paths != home.config.shard_search_paths
                    });
                    if changed || config_paths_changed {
                        self.home_install_dir.update(cx, |input, cx| {
                            let path = home
                                .config
                                .install_dir
                                .as_ref()
                                .map(|path| path.to_string_lossy().into_owned())
                                .unwrap_or_default();
                            input.set_value(path, cx);
                        });
                        self.home_shard_paths.update(cx, |input, cx| {
                            let paths = home
                                .config
                                .shard_search_paths
                                .iter()
                                .map(|path| path.to_string_lossy())
                                .collect::<Vec<_>>()
                                .join("\n");
                            input.set_value(paths, cx);
                        });
                    }
                    if self.panel != Some(Panel::Create) {
                        self.workspace_creation.language =
                            home.config.default_language.unwrap_or(Language::Rust);
                    }
                    if changed {
                        let has_workspace_model = self
                            .workspace
                            .as_ref()
                            .and_then(|workspace| workspace.spec.as_ref())
                            .is_some_and(|spec| {
                                !spec.model_source.is_empty() && !spec.model_name.is_empty()
                            });
                        if !has_workspace_model {
                            self.settings.apply_home_defaults(&home.config, cx);
                        }
                    }
                    self.home = Some(home);
                }
                Event::Providers(statuses) => {
                    self.providers = statuses;
                }
                Event::Setup(steps) => {
                    self.setup_steps = steps;
                }
                Event::Progress(event) => {
                    self.timeline.apply(*event);
                    timeline_updated = true;
                }
                Event::Telemetry(rows) => {
                    for row in rows {
                        self.telemetry.insert(row.id, row);
                    }
                }
                Event::Finished(status) => {
                    self.activity = Activity::Idle;
                    self.busy = false;
                    self.timeline.finish(status);
                    timeline_updated = true;
                    if self.close_after_run {
                        window.remove_window();
                    }
                }
                Event::Diff { commit, patch } => {
                    if self
                        .history_diff
                        .as_ref()
                        .is_some_and(|(selected, _)| *selected == commit)
                    {
                        self.history_diff = Some((commit, Some(patch)));
                    }
                    self.busy = false;
                }
                Event::Message(message) => {
                    self.notice = Some((false, message));
                    self.busy = false;
                }
                Event::Error(message) => {
                    if let Some((_, patch)) = &mut self.history_diff
                        && patch.is_none()
                    {
                        self.history_diff = None;
                    }
                    self.notice = Some((true, message));
                    self.busy = false;
                    self.creating = false;
                }
            }
        }
        if follow && timeline_updated {
            self.timeline_scroll.scroll_to_bottom();
        }
        if updated {
            cx.notify();
        }
    }

    fn pick(&mut self, directory: bool, cx: &mut Context<Self>) {
        self.choose_path(
            if directory {
                PathChoice::Workspace
            } else {
                PathChoice::ShardPack
            },
            cx,
        );
    }

    fn pick_workspace_parent(&mut self, cx: &mut Context<Self>) {
        self.choose_path(PathChoice::WorkspaceParent, cx);
    }

    fn pick_home(&mut self, cx: &mut Context<Self>) {
        self.choose_path(PathChoice::SisuHome, cx);
    }

    fn choose_path(&mut self, choice: PathChoice, cx: &mut Context<Self>) {
        if self.busy || self.activity != Activity::Idle {
            return;
        }
        let files = matches!(choice, PathChoice::ShardPack);
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files,
            directories: !files,
            multiple: false,
            prompt: Some(
                match choice {
                    PathChoice::Workspace => "Open workspace",
                    PathChoice::WorkspaceParent => "Choose where to create the workspace",
                    PathChoice::SisuHome => "Choose Sisu home",
                    PathChoice::ShardPack => "Choose a JSONL knowledge pack",
                }
                .into(),
            ),
        });
        cx.spawn(async move |weak, cx| {
            let result = receiver.await;
            let _ = weak.update(cx, |app, cx| {
                if app.activity != Activity::Idle || app.busy {
                    return;
                }
                match result {
                    Ok(Ok(Some(paths))) => {
                        if let Some(path) = paths.into_iter().next() {
                            let request = match choice {
                                PathChoice::Workspace => Request::Inspect(path),
                                PathChoice::WorkspaceParent => {
                                    app.workspace_creation.parent = Some(path);
                                    cx.notify();
                                    return;
                                }
                                PathChoice::SisuHome => Request::SetHome(Some(path)),
                                PathChoice::ShardPack => Request::PackShard {
                                    input: path,
                                    output: input_path(&app.settings.shard_output, cx),
                                },
                            };
                            app.submit(request, true, cx);
                        }
                    }
                    Ok(Err(error)) => {
                        app.notice = Some((true, error.to_string()));
                        cx.notify();
                    }
                    _ => {}
                }
            });
        })
        .detach();
    }

    fn create_workspace(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.activity != Activity::Idle {
            return;
        }
        let request = (|| {
            let parent = self
                .workspace_creation
                .parent
                .clone()
                .ok_or_else(|| anyhow::anyhow!("Choose where to create the workspace."))?;
            let name = nonempty(self.workspace_creation.name.read(cx).value())
                .ok_or_else(|| anyhow::anyhow!("Enter a workspace name."))?;
            let framework = nonempty(self.workspace_creation.framework.read(cx).value())
                .map(|value| FrameworkSpec::parse(&value))
                .transpose()?;
            Ok(CreateRequest {
                parent,
                name,
                language: self.workspace_creation.language,
                model: None,
                framework,
                verify_cmds: verification_commands(
                    self.workspace_creation.verifiers.read(cx).value(),
                ),
                shards_dir: self.settings.shards_dir(cx),
            })
        })();
        match request {
            Ok(request) => self.creating = self.submit(Request::Create(request), true, cx),
            Err(error) => self.show_error(error, cx),
        }
    }

    fn reset_home(&mut self, cx: &mut Context<Self>) {
        if self.activity == Activity::Idle && !self.busy {
            self.submit(Request::SetHome(None), true, cx);
        }
    }

    fn save_defaults(&mut self, clear: bool, cx: &mut Context<Self>) {
        if self.busy || self.activity != Activity::Idle {
            return;
        }
        let language = if clear { None } else { self.settings.language };
        let model = if clear {
            Ok(None)
        } else {
            self.settings.model_selection(cx)
        };
        match model {
            Ok(model) if clear || model.is_some() || language.is_some() => {
                self.submit(Request::SaveDefaults { model, language }, true, cx);
            }
            Ok(_) => self.show_error(
                anyhow::anyhow!("Choose a model or language to save as a default."),
                cx,
            ),
            Err(error) => self.show_error(error, cx),
        }
    }

    fn save_home_paths(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.activity != Activity::Idle {
            return;
        }
        let install_dir = input_path(&self.home_install_dir, cx);
        let shard_search_paths = self
            .home_shard_paths
            .read(cx)
            .value()
            .lines()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .collect();
        self.submit(
            Request::SaveHomePaths {
                install_dir,
                shard_search_paths,
            },
            true,
            cx,
        );
    }

    fn select_mode(&mut self, mode: ExecutionMode, cx: &mut Context<Self>) {
        if self.activity == Activity::Idle && !self.busy {
            self.mode = mode;
            cx.notify();
        }
    }

    fn show_error(&mut self, error: anyhow::Error, cx: &mut Context<Self>) {
        self.notice = Some((true, error.to_string()));
        cx.notify();
    }

    fn run(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.activity != Activity::Idle {
            return;
        }
        let Some(workspace) = &self.workspace else {
            self.pick(true, cx);
            return;
        };
        let prompt = self.prompt.read(cx).value().trim().to_owned();
        if prompt.is_empty() {
            self.notice = Some((true, "Enter a prompt.".to_owned()));
            cx.notify();
            return;
        }
        let model = match self.settings.model_config(cx) {
            Ok(Some(model)) => model,
            Ok(None) => {
                self.panel = Some(Panel::Settings);
                self.show_error(anyhow::anyhow!("Choose a provider and enter a model."), cx);
                return;
            }
            Err(error) => {
                self.panel = Some(Panel::Settings);
                self.show_error(error, cx);
                return;
            }
        };
        let request = match self.settings.run_request(
            workspace.root.clone(),
            prompt.clone(),
            self.mode,
            model,
            cx,
        ) {
            Ok(request) => request,
            Err(error) => {
                self.show_error(error, cx);
                return;
            }
        };
        if self.submit(Request::Run(request), false, cx) {
            self.activity = Activity::Running;
            self.timeline.start(prompt, self.mode);
            self.timeline_scroll.scroll_to_bottom();
            cx.notify();
        }
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if self.activity == Activity::Running {
            self.worker.stop();
            self.activity = Activity::Stopping;
            cx.notify();
        }
    }

    fn toggle_panel(&mut self, panel: Panel, window: &mut Window, cx: &mut Context<Self>) {
        if self.panel == Some(panel) {
            self.close_panel(window, cx);
        } else {
            self.panel = Some(panel);
            cx.notify();
        }
    }

    fn close_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.panel.take().is_some() {
            self.settings
                .key
                .update(cx, |input, cx| input.set_value(String::new(), cx));
            self.prompt.read(cx).focus_handle(cx).focus(window, cx);
            cx.notify();
        }
    }

    fn select_provider(&mut self, provider: Provider, cx: &mut Context<Self>) {
        if Some(provider) == self.settings.provider {
            return;
        }
        self.settings.provider = Some(provider);
        for field in [
            &self.settings.model,
            &self.settings.endpoint,
            &self.settings.key,
        ] {
            field.update(cx, |input, cx| input.set_value(String::new(), cx));
        }
        cx.notify();
    }

    fn credential(&mut self, remove: bool, cx: &mut Context<Self>) {
        let Some(Provider::Api(provider)) = self.settings.provider else {
            return;
        };
        if self.busy || self.activity != Activity::Idle {
            return;
        }
        let request = if remove {
            Request::RemoveCredential(provider)
        } else {
            let key = self.settings.key.read(cx).value().trim().to_owned();
            if key.is_empty() {
                self.notice = Some((true, "Enter an API key to save.".to_owned()));
                cx.notify();
                return;
            }
            let base_url = nonempty(self.settings.endpoint.read(cx).value());
            Request::SaveCredential {
                provider,
                key,
                base_url,
            }
        };
        if self.submit(request, true, cx) {
            self.settings
                .key
                .update(cx, |input, cx| input.set_value(String::new(), cx));
        }
    }

    fn load_diff(&mut self, commit: String, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.as_ref() else {
            return;
        };
        if self.busy || self.activity != Activity::Idle {
            return;
        }
        if self
            .history_diff
            .as_ref()
            .is_some_and(|(selected, _)| *selected == commit)
        {
            self.history_diff = None;
            cx.notify();
            return;
        }
        if self.submit(
            Request::Diff {
                root: workspace.root.clone(),
                commit: commit.clone(),
            },
            true,
            cx,
        ) {
            self.history_diff = Some((commit, None));
            cx.notify();
        }
    }

    fn verifier_preview(&self, cx: &App) -> String {
        let language = self.settings.language.or(self
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.language));
        let commands = self
            .settings
            .verifier_override(cx)
            .or_else(|| language.map(|language| LanguageConfig::new(language).verify_commands()));
        commands
            .map(|commands| commands.join("  ·  "))
            .unwrap_or_else(|| "Select a workspace to preview verification".to_owned())
    }
}

impl Render for SisuApp {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_window(cx)
    }
}

fn main() -> Result<()> {
    let worker = Worker::new()?;
    let initial = std::env::args_os().nth(1).map(PathBuf::from);
    gpui_platform::application().run(move |cx: &mut App| {
        let fonts = cx.text_system();
        let _ = fonts.add_fonts(vec![
            Cow::Borrowed(include_bytes!("assets/Geist-Variable.ttf")),
            Cow::Borrowed(include_bytes!("assets/GeistMono-Variable.ttf")),
        ]);
        let available = fonts.all_font_names();
        let font = if available.iter().any(|name| name == "Geist") {
            "Geist"
        } else {
            ".SystemUIFont"
        };
        let code_font = if available.iter().any(|name| name == "Geist Mono") {
            "Geist Mono"
        } else {
            font
        };
        TextInput::bind_keys(cx);
        cx.bind_keys([
            KeyBinding::new(
                if cfg!(target_os = "macos") {
                    "cmd-enter"
                } else {
                    "ctrl-enter"
                },
                RunPrompt,
                None,
            ),
            KeyBinding::new("escape", ClosePanel, None),
            KeyBinding::new("tab", FocusNext, None),
            KeyBinding::new("shift-tab", FocusPrevious, None),
        ]);
        let bounds = Bounds::centered(None, size(px(1040.), px(760.)), cx);
        cx.open_window(
            WindowOptions {
                titlebar: Some(TitlebarOptions {
                    title: Some("sisu".into()),
                    ..Default::default()
                }),
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(650.), px(520.))),
                ..Default::default()
            },
            move |window, cx| {
                cx.new(|cx| {
                    SisuApp::new(worker, initial, font.into(), code_font.into(), window, cx)
                })
            },
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });
    Ok(())
}
