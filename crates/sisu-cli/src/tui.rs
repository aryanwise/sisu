//! The terminal owns rendering and input; the command worker owns the session.
mod clipboard;
mod selection;
mod view;

use std::collections::VecDeque;
use std::io::{self, Stdout};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossterm::cursor::Show;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event as TerminalEvent, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    MouseButton, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Position;
use serde_json::Value;
use sisu_core::{AgentEvent, ProjectPlan, TaskStatus};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{MissedTickBehavior, interval};
use tokio_stream::StreamExt;

use self::selection::Selection;
use crate::commands::{self, Command};
use crate::display::{Event, Phase, Update};
use crate::input::{Editor, Submission};
use crate::llm::MessageRole;
use crate::session::{Mode, SavedBuild, SavedChange};

pub struct Request {
    pub input: RequestInput,
    pub cancel: oneshot::Receiver<()>,
}

pub enum RequestInput {
    Prompt(String),
    Command(Command),
}

pub async fn run(
    workspace: &Path,
    context_limit: u64,
    no_color: bool,
    editor: Editor,
    requests: mpsc::Sender<Request>,
    mut updates: mpsc::UnboundedReceiver<Update>,
) -> Result<(), String> {
    let (guard, mut terminal) = TerminalGuard::enter().map_err(terminal_error)?;
    let mut terminal_events = EventStream::new();
    let mut tick = interval(Duration::from_millis(40));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let interrupt = tokio::signal::ctrl_c();
    tokio::pin!(interrupt);
    let mut ui = Ui::new(workspace, context_limit, no_color, editor);
    let mut dirty = true;
    let mut drawn_time = 0;
    let mut selection_start = None;
    let mut selection = None;

    while guard.0.load(Ordering::Acquire) {
        tokio::select! {
            update = updates.recv() => {
                match update {
                    Some(Update::Exit) | None => break,
                    Some(update) => ui.update(update),
                }
                if ui.quit_after_run && ui.started.is_none() {
                    break;
                }
                dirty = true;
            }
            event = terminal_events.next() => {
                match event.transpose().map_err(terminal_error)? {
                    Some(TerminalEvent::Key(key)) if key.kind != KeyEventKind::Release => {
                        selection_start = None;
                        selection = None;
                        if ui.key(key, &requests)? { break; }
                    }
                    Some(TerminalEvent::Paste(text))
                        if ui.view == Screen::Conversation && ui.started.is_none() => {
                            selection_start = None;
                            selection = None;
                            ui.editor.paste(text);
                        }
                    Some(TerminalEvent::Mouse(mouse)) => match mouse.kind {
                        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                            selection_start = None;
                            selection = None;
                            ui.scroll(if mouse.kind == MouseEventKind::ScrollUp { -1 } else { 1 });
                        }
                        MouseEventKind::Down(MouseButton::Left) => {
                            selection_start = Some(Position::new(mouse.column, mouse.row));
                            selection = None;
                        }
                        MouseEventKind::Drag(MouseButton::Left) => {
                            if let Some(start) = selection_start {
                                selection = Some(Selection::new(start, Position::new(mouse.column, mouse.row)));
                            }
                        }
                        MouseEventKind::Up(MouseButton::Left) => {
                            let Some(start) = selection_start.take() else { continue };
                            let end = Position::new(mouse.column, mouse.row);
                            if start != end || selection.is_some() {
                                let range = Selection::new(start, end);
                                let mut text = String::new();
                                terminal.draw(|frame| {
                                    ui.draw(frame);
                                    range.paint(frame.buffer_mut(), Some(&mut text));
                                }).map_err(terminal_error)?;
                                selection = Some(range);
                                if !text.trim().is_empty()
                                    && let Err(error) = clipboard::copy(&text).await
                                {
                                    ui.error(&format!("Cannot copy selection: {error}"));
                                }
                            }
                        }
                        _ => continue,
                    },
                    Some(TerminalEvent::Resize(..)) => {
                        selection_start = None;
                        selection = None;
                    }
                    None => break,
                    _ => {}
                }
                dirty = true;
            }
            signal = &mut interrupt => {
                signal.map_err(terminal_error)?;
                if ui.started.is_none() { break; }
                interrupt.set(tokio::signal::ctrl_c());
                ui.cancel();
                dirty = true;
            }
            _ = tick.tick() => {
                if !guard.0.load(Ordering::Acquire) { break; }
                let elapsed = ui.elapsed().as_millis() / 100;
                if dirty || elapsed != drawn_time {
                    terminal.draw(|frame| {
                        ui.draw(frame);
                        if let Some(range) = selection {
                            range.paint(frame.buffer_mut(), None);
                        }
                    }).map_err(terminal_error)?;
                    drawn_time = elapsed;
                    dirty = false;
                }
            }
        }
    }
    Ok(())
}

fn terminal_error(error: io::Error) -> String {
    format!("Terminal UI failed: {error}")
}

struct TerminalGuard(Arc<AtomicBool>);

impl TerminalGuard {
    fn enter() -> io::Result<(Self, Terminal<CrosstermBackend<Stdout>>)> {
        enable_raw_mode()?;
        let guard = Self(Arc::new(AtomicBool::new(true)));
        let active = guard.0.clone();
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            Self::restore(&active);
            previous(info);
        }));

        let mut output = io::stdout();
        execute!(
            output,
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture
        )?;
        let terminal = Terminal::new(CrosstermBackend::new(output))?;
        Ok((guard, terminal))
    }

    fn restore(active: &AtomicBool) {
        if active.swap(false, Ordering::AcqRel) {
            let _ = execute!(io::stdout(), DisableMouseCapture);
            let _ = disable_raw_mode();
            let _ = execute!(
                io::stdout(),
                DisableBracketedPaste,
                LeaveAlternateScreen,
                Show
            );
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        Self::restore(&self.0);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Screen {
    Conversation,
    Help,
    Logs,
    Changes,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    User,
    Reply,
    Plan,
    Command,
    Result,
    Progress,
    File,
    Success,
    Error,
}

struct Entry {
    kind: EntryKind,
    text: String,
}

#[derive(Default)]
struct Transcript {
    entries: VecDeque<Entry>,
    bytes: usize,
}

impl Transcript {
    fn add(&mut self, kind: EntryKind, text: &str) {
        self.entries.push_back(Entry {
            kind,
            text: String::new(),
        });
        self.append(text);
    }

    fn append(&mut self, text: &str) {
        let entry = self.entries.back_mut().expect("transcript entry exists");
        let previous = entry.text.len();
        push_text(&mut entry.text, text);
        self.bytes = self.bytes - previous + entry.text.len();
        while self.bytes > TEXT_LIMIT || self.entries.len() > 256 {
            let removed = self
                .entries
                .pop_front()
                .expect("transcript exceeds its limit");
            self.bytes -= removed.text.len();
        }
    }
}

#[derive(Default)]
struct Changes {
    target: Option<(String, String)>,
    proposals: Vec<Patch>,
    applied: Vec<String>,
    checkpoint_diff: Option<String>,
}

struct Patch {
    file: String,
    before: String,
    after: String,
}

struct HelpDetail {
    title: String,
    text: String,
    draft: Option<String>,
}

struct Ui {
    workspace: PathBuf,
    context_limit: u64,
    no_color: bool,
    editor: Editor,
    ready: bool,
    model: String,
    mode: Mode,
    phase: Phase,
    view: Screen,
    completions: Vec<String>,
    transcript: Transcript,
    transcript_scroll: Scroll,
    log: String,
    log_scroll: Scroll,
    changes: Changes,
    change_scroll: Scroll,
    help: Option<HelpDetail>,
    help_scroll: Scroll,
    help_selection: usize,
    chat_streamed: bool,
    prompt_tokens: Option<TokenCount>,
    completion_tokens: Option<TokenCount>,
    completion_bytes: u64,
    retried: bool,
    started: Option<Instant>,
    activity: &'static str,
    duration: Duration,
    cancel_request: Option<oneshot::Sender<()>>,
    quit_after_run: bool,
}

impl Ui {
    fn new(workspace: &Path, context_limit: u64, no_color: bool, editor: Editor) -> Self {
        Self {
            workspace: workspace.to_path_buf(),
            context_limit,
            no_color,
            editor,
            ready: false,
            model: String::new(),
            mode: Mode::default(),
            phase: Phase::Idle,
            view: Screen::Conversation,
            completions: Vec::new(),
            transcript: Transcript::default(),
            transcript_scroll: Scroll::tail(),
            log: String::new(),
            log_scroll: Scroll::tail(),
            changes: Changes::default(),
            change_scroll: Scroll::default(),
            help: None,
            help_scroll: Scroll::default(),
            help_selection: 0,
            chat_streamed: false,
            prompt_tokens: None,
            completion_tokens: None,
            completion_bytes: 0,
            retried: false,
            started: None,
            activity: "Working",
            duration: Duration::ZERO,
            cancel_request: None,
            quit_after_run: false,
        }
    }

    fn elapsed(&self) -> Duration {
        self.started.map_or(self.duration, |start| start.elapsed())
    }

    fn key(&mut self, key: KeyEvent, requests: &mpsc::Sender<Request>) -> Result<bool, String> {
        match (key.code, key.modifiers) {
            (KeyCode::Char('d'), KeyModifiers::CONTROL) => return Ok(self.quit()),
            (KeyCode::Esc, _) if self.view != Screen::Conversation => {
                self.view = Screen::Conversation
            }
            (KeyCode::Esc, _) | (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                if self.started.is_some() {
                    self.cancel();
                } else {
                    self.editor.clear();
                }
            }
            (KeyCode::F(1), KeyModifiers::NONE) if self.view == Screen::Help => {
                self.view = Screen::Conversation;
            }
            (KeyCode::F(1), KeyModifiers::NONE) => self.show_help(None),
            (KeyCode::Char('l'), KeyModifiers::CONTROL) => self.toggle(Screen::Logs),
            (KeyCode::Char('t'), KeyModifiers::CONTROL) => self.toggle(Screen::Changes),
            (KeyCode::Enter, KeyModifiers::NONE)
                if self.view == Screen::Help
                    && key.kind == KeyEventKind::Press
                    && self.ready
                    && self.started.is_none() =>
            {
                let draft = match &self.help {
                    Some(detail) => detail.draft.clone(),
                    None => Some(view::help_command(self.help_selection)),
                };
                if let Some(command) = draft {
                    self.editor.prefill(&command);
                    self.view = Screen::Conversation;
                }
            }
            (KeyCode::Home | KeyCode::End, KeyModifiers::NONE)
                if self.view == Screen::Help && self.help.is_none() =>
            {
                self.help_selection = if key.code == KeyCode::Home {
                    0
                } else {
                    view::help_command_count() - 1
                };
            }
            (
                KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown,
                KeyModifiers::NONE,
            ) => {
                let lines = match key.code {
                    KeyCode::Up => -1,
                    KeyCode::Down => 1,
                    KeyCode::PageUp => -10,
                    _ => 10,
                };
                self.scroll(lines);
            }
            _ if self.view == Screen::Conversation && self.ready && self.started.is_none() => {
                match self.editor.handle_key(key, &self.completions) {
                    Ok(Some(input)) => self.submit(input, requests)?,
                    Ok(None) => {}
                    Err(error) => self.error(&error),
                }
            }
            _ => {}
        }
        Ok(false)
    }

    fn scroll(&mut self, lines: isize) {
        match self.view {
            Screen::Conversation => self.transcript_scroll.move_by(lines, true),
            Screen::Logs => self.log_scroll.move_by(lines, true),
            Screen::Changes => self.change_scroll.move_by(lines, false),
            Screen::Help if self.help.is_some() => self.help_scroll.move_by(lines, false),
            Screen::Help => {
                self.help_selection = self
                    .help_selection
                    .saturating_add_signed(lines)
                    .min(view::help_command_count() - 1);
            }
        }
    }

    fn toggle(&mut self, view: Screen) {
        self.view = if self.view == view {
            Screen::Conversation
        } else {
            view
        };
    }

    fn show_help(&mut self, command: Option<&str>) {
        self.help = command.map(|command| {
            let name = command.trim_start_matches('/');
            let help = match name {
                "logs" => Ok("Open workspace check output, errors, model activity, and retries. Ctrl+L opens this view during a request.".into()),
                "changes" => Ok("Open the current target, AST slice, proposed edit, and files changed by repair. Ctrl+T opens this view during a request.".into()),
                command => commands::help_text(Some(command)),
            };
            let (text, draft) = match help {
                Ok(text) => (
                    text,
                    Some(view::help_command_named(name).unwrap_or_else(|| format!("/{name} "))),
                ),
                Err(error) => (error, None),
            };
            HelpDetail {
                title: clean_title(name),
                text,
                draft,
            }
        });
        self.help_scroll = Scroll::default();
        self.help_selection = 0;
        self.view = Screen::Help;
    }

    fn submit(
        &mut self,
        submission: Submission,
        requests: &mpsc::Sender<Request>,
    ) -> Result<(), String> {
        let (input, activity, uses_model) = match submission {
            Submission::Logs => {
                self.view = Screen::Logs;
                return Ok(());
            }
            Submission::Changes => {
                self.view = Screen::Changes;
                return Ok(());
            }
            Submission::Command {
                command: Command::Help { command },
                ..
            } => {
                self.show_help(command.as_deref());
                return Ok(());
            }
            Submission::Prompt(prompt) => {
                self.transcript.add(EntryKind::User, &prompt);
                let activity = match self.mode {
                    Mode::Chat => "Responding",
                    Mode::Plan => "Planning",
                    Mode::Build => "Building",
                };
                if self.mode == Mode::Build {
                    self.reset_changes();
                }
                (RequestInput::Prompt(prompt), activity, true)
            }
            Submission::Command { command, line } => {
                self.transcript.add(EntryKind::Command, &line);
                let (activity, uses_model) = match &command {
                    Command::Open { .. } => ("Opening workspace", false),
                    Command::Create { .. } => ("Creating workspace", false),
                    Command::Chat { .. } => ("Responding", true),
                    Command::Plan { goal }
                        if !goal.is_empty() && goal != &["validate"] && goal[0] != "load" =>
                    {
                        ("Planning", true)
                    }
                    Command::Build { .. } => {
                        self.reset_changes();
                        ("Building", true)
                    }
                    Command::Run { preview: false, .. } | Command::Retry { .. } => {
                        self.changes.checkpoint_diff = None;
                        ("Building", true)
                    }
                    Command::Check { .. } | Command::Repair { .. } => {
                        self.reset_changes();
                        ("Checking", true)
                    }
                    _ => ("Working", false),
                };
                (RequestInput::Command(command), activity, uses_model)
            }
        };
        let (cancel, receiver) = oneshot::channel();
        requests
            .try_send(Request {
                input,
                cancel: receiver,
            })
            .map_err(|error| format!("Cannot submit the command: {error}"))?;
        self.cancel_request = Some(cancel);
        self.phase = Phase::Running;
        self.activity = activity;
        self.started = Some(Instant::now());
        self.transcript_scroll = Scroll::tail();
        if uses_model {
            self.prompt_tokens = None;
            self.completion_tokens = None;
            self.completion_bytes = 0;
            self.retried = false;
        }
        self.chat_streamed = false;
        Ok(())
    }

    fn quit(&mut self) -> bool {
        if self.started.is_none() {
            return true;
        }
        self.quit_after_run = true;
        self.cancel();
        false
    }

    fn reset_changes(&mut self) {
        self.changes = Changes::default();
        self.change_scroll = Scroll::default();
    }

    fn cancel(&mut self) {
        if self
            .cancel_request
            .take()
            .is_some_and(|cancel| cancel.send(()).is_ok())
        {
            self.activity = "Cancelling";
            self.phase = Phase::Running;
            self.record("Cancelling…");
        }
    }

    fn update(&mut self, update: Update) {
        match update {
            Update::Event(event) => self.event(event),
            Update::Agent(event) => match event {
                AgentEvent::Status(status) => {
                    self.completion_bytes = 0;
                    self.completion_tokens = None;
                    self.retried = false;
                    self.record(&status);
                }
                AgentEvent::Token(text) => {
                    push_text(&mut self.log, &text);
                    self.count_delta(&text);
                }
                AgentEvent::Retry { attempt, reason } => {
                    self.retried = true;
                    self.record(&format!("Retry after attempt {attempt} · {reason}"));
                }
                AgentEvent::Usage(usage) => {
                    // Rig represents an unreported provider count as zero.
                    if usage.prompt_tokens > 0 {
                        self.prompt_tokens = Some(TokenCount::Reported(usage.prompt_tokens));
                    }
                    if usage.completion_tokens > 0 {
                        self.completion_tokens =
                            Some(TokenCount::Reported(usage.completion_tokens));
                    }
                }
            },
            Update::Preview { file, lines, text } => self.set_target(&file, lines, &text),
            Update::Patch {
                file,
                original,
                replacement,
            } => {
                if self.changes.proposals.len() == 16 {
                    self.changes.proposals.remove(0);
                }
                self.changes.proposals.push(Patch {
                    file: clean_title(&file),
                    before: preview_text(&original),
                    after: preview_text(&replacement),
                });
            }
            Update::Workspace {
                path,
                context_limit,
                editor,
            } => {
                self.workspace = path;
                self.context_limit = context_limit;
                self.editor = editor;
                self.prompt_tokens = None;
                self.completion_tokens = None;
                self.completion_bytes = 0;
                self.retried = false;
            }
            Update::Conversation(messages) => {
                self.transcript = Transcript::default();
                self.transcript_scroll = Scroll::tail();
                for message in messages {
                    match message.role {
                        MessageRole::User => self.transcript.add(EntryKind::User, &message.content),
                        MessageRole::Assistant => {
                            if let Ok(plan) = serde_json::from_str::<ProjectPlan>(&message.content)
                            {
                                self.transcript.add(EntryKind::Plan, &format_plan(plan));
                            } else {
                                self.transcript.add(EntryKind::Reply, &message.content);
                            }
                        }
                        MessageRole::System => {}
                    }
                }
            }
            Update::BuildHistory(history) => self.restore_build_history(history),
            Update::Log(message) => self.record(&message),
            Update::Progress(message) => self.activity_entry(EntryKind::Progress, &message),
            Update::Applied(files) => self.applied_files(files),
            Update::Verified(message) => self.activity_entry(EntryKind::Success, &message),
            Update::Phase(phase) => self.phase = phase,
            Update::BudgetEstimate(tokens) => {
                self.prompt_tokens = Some(TokenCount::Estimated(tokens))
            }
            Update::CompletionEstimate(tokens) => {
                self.completion_tokens = Some(TokenCount::Estimated(tokens))
            }
            Update::Ready {
                model,
                mode,
                completions,
                phase,
            } => {
                self.ready = true;
                self.model = clean_title(&model);
                self.mode = mode;
                self.completions = completions;
                self.phase = phase;
                if let Some(started) = self.started.take() {
                    self.duration = started.elapsed();
                }
                self.cancel_request = None;
            }
            Update::Exit => {}
        }
    }

    fn event(&mut self, event: Event) {
        match event {
            Event::Started { operation } => {
                if operation == "build" {
                    self.activity = "Building";
                }
                self.record(&format!("{operation} started"));
            }
            Event::Delta { text } => {
                if !self.chat_streamed {
                    self.transcript.add(EntryKind::Reply, "");
                    self.chat_streamed = true;
                }
                self.transcript.append(&text);
                self.count_delta(&text);
            }
            Event::Finished { operation, .. } => self.record(&format!("{operation} finished")),
            Event::Cancelled { operation } => self.result(&format!("{operation} cancelled")),
            Event::Failed { message } => self.error(&message),
            Event::Output { kind, data } => self.output(&kind, data),
        }
    }

    fn output(&mut self, kind: &str, data: Value) {
        match kind {
            "clear" => {
                self.transcript = Transcript::default();
                self.log.clear();
                self.log_scroll = Scroll::tail();
            }
            "response" => {
                if !self.chat_streamed {
                    self.transcript
                        .add(EntryKind::Reply, data.as_str().unwrap_or_default());
                }
            }
            "plan" => match serde_json::from_value::<ProjectPlan>(data) {
                Ok(plan) => self.transcript.add(EntryKind::Plan, &format_plan(plan)),
                Err(error) => self.error(&error.to_string()),
            },
            "check" => self.check_output(&data, true),
            "build_check" => self.check_output(&data, false),
            "build_setup" => {
                if let Some(step) = data.as_str() {
                    self.activity_entry(EntryKind::Progress, step);
                }
            }
            "build_repair" => {
                self.phase = Phase::Repairing;
                self.activity_entry(
                    EntryKind::Progress,
                    &format!("Repair attempt {} of {}", data["attempt"], data["limit"]),
                );
                if let Some(reason) = data["reason"].as_str() {
                    self.record(reason);
                }
            }
            "diff" | "restore_preview" => {
                self.reset_changes();
                if let Some(patch) = data["patch"].as_str() {
                    self.changes.checkpoint_diff = Some(preview_text(patch));
                } else if let Ok(changes) =
                    serde_json::from_value::<std::collections::BTreeMap<PathBuf, SavedChange>>(data)
                {
                    for (file, change) in changes {
                        self.saved_file(file, change);
                    }
                }
                self.view = Screen::Changes;
            }
            "restore" => {
                self.reset_changes();
                self.result("Checkpoint restored.");
            }
            "create" => self.result(&format!(
                "Created workspace {}\nWorkspace check  {}",
                data["workspace"].as_str().unwrap_or_default(),
                data["check_command"].as_str().unwrap_or_default()
            )),
            "workspace" => self.result(&format!(
                "Active workspace {}",
                data["workspace"].as_str().unwrap_or_default()
            )),
            "build" => {
                let milestones = data["completed"].as_array().map_or(0, Vec::len);
                let files = self.changes.applied.len();
                let mut summary = String::from("Build verified");
                if milestones > 0 {
                    let label = if milestones == 1 {
                        "milestone"
                    } else {
                        "milestones"
                    };
                    summary.push_str(&format!(" · {milestones} {label}"));
                }
                let label = if files == 1 { "file" } else { "files" };
                summary.push_str(&format!(" · {files} {label} changed"));
                self.activity_entry(EntryKind::Success, &summary);
            }
            "repair" => self.repair_output(&data),
            "config" => {
                let mut lines = Vec::new();
                for (label, key) in [
                    ("Model", "model"),
                    ("Endpoint", "endpoint"),
                    ("Context", "context_limit"),
                    ("Timeout", "timeout_secs"),
                ] {
                    let value = data[key]
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| data[key].to_string());
                    let origin = data["origins"][key].as_str().unwrap_or("unknown source");
                    lines.push(format!("{label:<8}  {value}  ·  {origin}"));
                }
                self.result(&lines.join("\n"));
            }
            "model" => self.result(&format!("Model  {}", data.as_str().unwrap_or_default())),
            "mode" => self.result(&format!("Mode  {}", data.as_str().unwrap_or_default())),
            "status" => {
                let session = data["session"].as_str().unwrap_or("none");
                self.result(&format!(
                    "Session {session} · {}",
                    data["status"].as_str().unwrap_or("idle")
                ));
                if let Some(message) = data["last_error"].as_str() {
                    self.error(message);
                }
            }
            _ => match data.as_str() {
                Some(text) => self.result(text),
                None => self.result(&serde_json::to_string_pretty(&data).unwrap_or_default()),
            },
        }
    }

    fn set_target(&mut self, file: &str, lines: Option<(usize, usize)>, text: &str) {
        let path = Path::new(file);
        let file = path.strip_prefix(&self.workspace).unwrap_or(path).display();
        let label = match lines {
            Some((start, end)) if start == end => format!("{file}:{start}"),
            Some((start, end)) => format!("{file}:{start}–{end}"),
            None => file.to_string(),
        };
        self.changes.target = Some((clean_title(&label), preview_text(text)));
    }

    fn restore_build_history(&mut self, history: Option<SavedBuild>) {
        self.reset_changes();
        self.log.clear();
        self.log_scroll = Scroll::tail();
        if let Some(build) = history {
            for (file, change) in build.changes {
                self.saved_file(file, change);
            }
            for check in build.checks {
                if let Some(milestone) = check.milestone {
                    self.record(&format!("Milestone {milestone}"));
                }
                self.check_output(
                    &serde_json::to_value(check.result).unwrap_or_default(),
                    false,
                );
            }
        }
    }

    fn saved_file(&mut self, file: PathBuf, change: SavedChange) {
        let file = clean_title(&file.to_string_lossy());
        self.changes.applied.push(file.clone());
        self.changes.proposals.push(Patch {
            file,
            before: preview_text(change.before.as_deref().unwrap_or_default()),
            after: preview_text(&change.after),
        });
    }

    fn check_output(&mut self, check: &Value, standalone: bool) {
        let passed = check["success"].as_bool() == Some(true);
        let title = if passed {
            "Check passed"
        } else {
            "Check failed"
        };
        let command = check["command"].as_str().unwrap_or_default();
        self.record(&format!("{title} · {command}"));
        for stream in ["stdout", "stderr"] {
            if let Some(output) = check[stream]
                .as_str()
                .filter(|text| !text.trim().is_empty())
            {
                self.record(output.trim_end());
            }
        }
        if !standalone {
            return;
        }
        if passed {
            self.transcript.add(EntryKind::Success, title);
        } else if let Some(file) = check["diagnostics"][0]["file"].as_str() {
            let diagnostic = &check["diagnostics"][0];
            let lines = diagnostic["line"]
                .as_u64()
                .map(|line| (line as usize, line as usize));
            let message = diagnostic["message"].as_str().unwrap_or_default();
            let excerpt = diagnostic["raw_excerpt"]
                .as_str()
                .filter(|text| !text.is_empty())
                .unwrap_or(message);
            self.set_target(file, lines, excerpt);
            self.error(&format!(
                "{title} · {file}\n{message}\nCtrl+L opens the full check log."
            ));
        } else {
            self.error("Check failed. Ctrl+L opens the full check log.");
        }
    }

    fn repair_output(&mut self, report: &Value) {
        let files = report["applied_patches"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|patch| patch["file"].as_str())
            .map(clean_title)
            .collect();
        self.applied_files(files);
        let status = report["status"]["status"].as_str().unwrap_or("finished");
        let attempts = report["attempts_run"].as_u64().unwrap_or_default();
        match status {
            "already_passing" => {
                self.activity_entry(EntryKind::Success, "Check passed. No repair needed.")
            }
            "resolved" => self.activity_entry(
                EntryKind::Success,
                &format!(
                    "Repair resolved · {attempts} {}\nCtrl+T opens the changes.",
                    if attempts == 1 { "attempt" } else { "attempts" }
                ),
            ),
            _ => self.error(&format!(
                "Repair {}. Ctrl+L opens the full log.",
                status.replace('_', " ")
            )),
        }
        self.check_output(&report["final_check"], false);
    }

    fn count_delta(&mut self, text: &str) {
        self.completion_bytes = self.completion_bytes.saturating_add(text.len() as u64);
        self.completion_tokens = Some(TokenCount::Estimated(self.completion_bytes.div_ceil(4)));
    }

    fn result(&mut self, text: &str) {
        self.activity_entry(EntryKind::Result, text);
    }

    fn activity_entry(&mut self, kind: EntryKind, text: &str) {
        self.transcript.add(kind, text);
        self.record(text);
    }

    fn applied_files(&mut self, files: Vec<String>) {
        for file in files {
            let file = clean_title(&file);
            if !self.changes.applied.contains(&file) {
                self.changes.applied.push(file.clone());
            }
            self.activity_entry(EntryKind::File, &file);
        }
    }

    fn error(&mut self, message: &str) {
        self.phase = Phase::Error;
        self.transcript.add(EntryKind::Error, message);
        self.record(&format!("Error · {message}"));
    }

    fn record(&mut self, text: &str) {
        if !self.log.is_empty() && !self.log.ends_with('\n') {
            self.log.push('\n');
        }
        push_text(&mut self.log, text);
        if !self.log.ends_with('\n') {
            self.log.push('\n');
        }
    }
}

fn format_plan(plan: ProjectPlan) -> String {
    let mut text = plan.goal;
    if !plan.language.is_empty() {
        text.push_str(&format!("\nLanguage  {}", plan.language));
    }
    for milestone in plan.milestones {
        let status = match milestone.status {
            TaskStatus::Pending => "",
            TaskStatus::InProgress => "  ·  running",
            TaskStatus::Generated => "  ·  unverified",
            TaskStatus::Completed => "  ·  verified",
            TaskStatus::Failed(_) => "  ·  failed",
        };
        text.push_str(&format!(
            "\n\n{}  {}{status}\n{}",
            milestone.id, milestone.title, milestone.description
        ));
        for criterion in milestone.done_when {
            text.push_str(&format!("\n  • {criterion}"));
        }
        if !milestone.depends_on.is_empty() {
            text.push_str(&format!(
                "\n  Depends on {}",
                milestone.depends_on.join(", ")
            ));
        }
    }
    if !plan.dependencies.is_empty() {
        text.push_str(&format!(
            "\n\nDependencies  {}",
            plan.dependencies.join(", ")
        ));
    }
    if !plan.check_command.is_empty() {
        text.push_str(&format!("\n\nSuggested check  {}", plan.check_command));
    }
    text
}

#[derive(Clone, Copy)]
enum TokenCount {
    Estimated(u64),
    Reported(u64),
}

impl TokenCount {
    fn label(count: Option<Self>) -> String {
        match count {
            Some(Self::Estimated(tokens)) => format!("~{tokens}"),
            Some(Self::Reported(tokens)) => tokens.to_string(),
            None => "—".into(),
        }
    }
}

#[derive(Default)]
struct Scroll {
    offset: usize,
    max_offset: usize,
    follow: bool,
}

impl Scroll {
    fn tail() -> Self {
        Self {
            follow: true,
            ..Self::default()
        }
    }

    fn move_by(&mut self, lines: isize, follow_tail: bool) {
        self.offset = self
            .offset
            .saturating_add_signed(lines)
            .min(self.max_offset);
        self.follow = follow_tail && self.offset == self.max_offset;
    }

    fn position(&mut self, line_count: usize, height: u16) -> u16 {
        self.max_offset = line_count
            .saturating_sub(height as usize)
            .min(u16::MAX as usize);
        self.offset = if self.follow {
            self.max_offset
        } else {
            self.offset.min(self.max_offset)
        };
        self.offset as u16
    }
}

// Keep display scrollback bounded independently of sessions and the on-disk journal.
const TEXT_LIMIT: usize = 64 * 1024;
const PREVIEW_LIMIT: usize = 12 * 1024;

fn push_text(buffer: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '\t' => buffer.push_str("    "),
            ch if ch == '\n' || !ch.is_control() => buffer.push(ch),
            _ => {}
        }
    }
    if buffer.len() > TEXT_LIMIT {
        let start = buffer.ceil_char_boundary(buffer.len() - TEXT_LIMIT);
        buffer.drain(..start);
    }
}

fn preview_text(text: &str) -> String {
    let mut preview = String::new();
    let end = text.floor_char_boundary(text.len().min(PREVIEW_LIMIT));
    push_text(&mut preview, &text[..end]);
    if end < text.len() {
        preview.push_str("\n… preview truncated");
    }
    preview
}

fn clean_title(text: &str) -> String {
    text.chars().filter(|ch| !ch.is_control()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_extends_one_reply_and_keeps_recent_entries() {
        let mut transcript = Transcript::default();
        transcript.add(EntryKind::User, "prompt");
        transcript.add(EntryKind::Reply, "a");
        transcript.append("bc");
        assert_eq!(transcript.entries.len(), 2);
        assert_eq!(transcript.entries.back().unwrap().text, "abc");
        transcript.append(&"λ".repeat(TEXT_LIMIT));
        assert_eq!(transcript.entries.len(), 1);
        assert_eq!(transcript.bytes, TEXT_LIMIT);
    }

    #[test]
    fn scrolling_only_follows_new_output_from_the_bottom() {
        let mut scroll = Scroll::tail();
        assert_eq!(scroll.position(30, 10), 20);
        scroll.move_by(-3, true);
        assert_eq!(scroll.position(35, 10), 17);
        scroll.move_by(20, true);
        assert_eq!(scroll.position(40, 10), 30);
    }

    #[test]
    fn terminal_text_removes_controls_and_retains_utf8() {
        let mut text = String::new();
        push_text(&mut text, "a\x1b\0\nλ");
        assert_eq!(text, "a\nλ");
        assert!(preview_text(&"λ".repeat(PREVIEW_LIMIT)).ends_with("… preview truncated"));
    }
}
