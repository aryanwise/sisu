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
    ApiProvider, Language, LanguageConfig, LocalProvider, ModelConfig, ModelSource,
    ProviderAuthStatus,
};

use crate::input::TextInput;
use crate::timeline::RunTimeline;
use crate::worker::{Event, Request, RunOptions, RunRequest, Worker, WorkspaceSnapshot};

actions!(sisu_ui, [RunPrompt, ClosePanel, FocusNext, FocusPrevious]);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Panel {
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
            options: RunOptions::default(),
        }
    }

    fn selected_model(&self, cx: &App) -> Option<(Provider, String)> {
        Some((self.provider?, nonempty(self.model.read(cx).value())?))
    }

    fn apply_workspace(&mut self, workspace: &WorkspaceSnapshot, cx: &mut App) {
        self.provider = None;
        self.language = workspace.spec.as_ref().map(|spec| spec.language);
        let mut endpoint = String::new();
        let mut model = String::new();
        let mut verifiers = String::new();
        if let Some(spec) = workspace.spec.as_ref() {
            match ModelSource::from_spec_label(&spec.model_source) {
                Ok(ModelSource::Local { provider, base_url }) => {
                    self.provider = Some(Provider::Local(provider));
                    endpoint = base_url.unwrap_or_default();
                }
                Ok(ModelSource::Api {
                    provider, base_url, ..
                }) => {
                    self.provider = Some(Provider::Api(provider));
                    endpoint = base_url.unwrap_or_default();
                }
                Err(_) => {}
            }
            model.clone_from(&spec.model_name);
            verifiers = spec.effective_verify_cmds().join("\n");
        }
        self.model
            .update(cx, |input, cx| input.set_value(model, cx));
        self.endpoint
            .update(cx, |input, cx| input.set_value(endpoint, cx));
        self.verifiers
            .update(cx, |input, cx| input.set_value(verifiers, cx));
        self.key
            .update(cx, |input, cx| input.set_value(String::new(), cx));
    }

    fn verifier_override(&self, cx: &App) -> Option<Vec<String>> {
        let commands: Vec<String> = self
            .verifiers
            .read(cx)
            .value()
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect();
        (!commands.is_empty()).then_some(commands)
    }

    fn run_request(
        &self,
        root: PathBuf,
        prompt: String,
        (provider, model_name): (Provider, String),
        cx: &App,
    ) -> Result<RunRequest> {
        let base_url = nonempty(self.endpoint.read(cx).value());
        let source = match provider {
            Provider::Local(provider) => ModelSource::Local { provider, base_url },
            Provider::Api(provider) => ModelSource::Api {
                provider,
                base_url,
                api_key: None,
            },
        };
        let temperature = number::<f64>(&self.temperature, "temperature", cx)?;
        if temperature.is_some_and(|value| !value.is_finite() || value < 0.0) {
            bail!("Temperature must be a finite, non-negative number.");
        }
        let model = ModelConfig::new(source, model_name)?
            .with_temperature(temperature)
            .with_max_tokens(number(&self.max_tokens, "output token limit", cx)?)
            .with_num_ctx(if provider == Provider::Local(LocalProvider::Ollama) {
                number(&self.num_ctx, "Ollama context size", cx)?
            } else {
                None
            });
        let mut options = self.options.clone();
        options.max_milestones = number(&self.max_milestones, "milestone limit", cx)?.unwrap_or(8);
        options.max_retries = number(&self.max_retries, "repair limit", cx)?.unwrap_or(3);
        if options.max_milestones == 0 {
            bail!("The milestone limit must be at least one.");
        }
        Ok(RunRequest {
            root,
            prompt,
            model: Some(model),
            language: self.language,
            verify_cmds: self.verifier_override(cx),
            options,
        })
    }
}

fn nonempty(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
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
    providers: Vec<ProviderAuthStatus>,
    telemetry: BTreeMap<i64, RerankLogRecord>,
    prompt: Entity<TextInput>,
    settings: Settings,
    panel: Option<Panel>,
    history_diff: Option<(String, Option<String>)>,
    timeline: RunTimeline,
    timeline_scroll: ScrollHandle,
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
            providers: Vec::new(),
            telemetry: BTreeMap::new(),
            prompt: cx.new(|cx| TextInput::new(cx, "Describe what to build…", true, false)),
            settings,
            panel: None,
            history_diff: None,
            timeline: RunTimeline::default(),
            timeline_scroll: ScrollHandle::new(),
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
                        if self.workspace.is_some() || workspace.spec.is_some() {
                            self.settings.apply_workspace(&workspace, cx);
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
                }
                Event::Providers(statuses) => {
                    self.providers = statuses;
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
        if self.busy || self.activity != Activity::Idle {
            return;
        }
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: !directory,
            directories: directory,
            multiple: false,
            prompt: Some(
                if directory {
                    "Open workspace"
                } else {
                    "Choose a JSONL knowledge pack"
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
                            let request = if directory {
                                Request::Inspect(path)
                            } else {
                                Request::PackShard {
                                    input: path,
                                    output: None,
                                }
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
        let Some(model) = self.settings.selected_model(cx) else {
            self.panel = Some(Panel::Settings);
            self.notice = Some((true, "Choose a provider and enter a model.".to_owned()));
            cx.notify();
            return;
        };
        let request =
            match self
                .settings
                .run_request(workspace.root.clone(), prompt.clone(), model, cx)
            {
                Ok(request) => request,
                Err(error) => {
                    self.notice = Some((true, error.to_string()));
                    cx.notify();
                    return;
                }
            };
        if self.submit(Request::Run(request), false, cx) {
            self.activity = Activity::Running;
            self.timeline.start(prompt);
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
