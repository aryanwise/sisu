use crate::input::Editor;
use crate::llm::ModelMessage;
use crate::session::{Mode, SavedBuild};
use serde::Serialize;
use serde_json::Value;
use sisu_core::AgentEvent;
use std::io::{self, Write};
use std::path::PathBuf;
use tokio::sync::mpsc::UnboundedSender;

/// The same events drive terminal output, JSON output, and the session journal.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Started { operation: String },
    Delta { text: String },
    Finished { operation: String, elapsed_ms: u128 },
    Cancelled { operation: String },
    Failed { message: String },
    Output { kind: String, data: Value },
}

#[derive(Clone, Copy)]
pub enum Phase {
    Idle,
    Running,
    Slicing,
    Repairing,
    Done,
    Error,
}

pub enum Update {
    Event(Event),
    Agent(AgentEvent),
    Log(String),
    Progress(String),
    Applied(Vec<String>),
    Verified(String),
    Preview {
        file: String,
        lines: Option<(usize, usize)>,
        text: String,
    },
    Patch {
        file: String,
        original: String,
        replacement: String,
    },
    Workspace {
        path: PathBuf,
        context_limit: u64,
        editor: Editor,
    },
    Conversation(Vec<ModelMessage>),
    BuildHistory(Option<SavedBuild>),
    Phase(Phase),
    BudgetEstimate(u64),
    CompletionEstimate(u64),
    Ready {
        model: String,
        mode: Mode,
        completions: Vec<String>,
        phase: Phase,
    },
    Exit,
}

pub struct Display {
    pub json: bool,
    pub quiet: bool,
    stream_open: bool,
    pub updates: Option<UnboundedSender<Update>>,
}

impl Display {
    pub fn new(json: bool, quiet: bool) -> Self {
        Self {
            json,
            quiet,
            stream_open: false,
            updates: None,
        }
    }

    pub fn for_tui(quiet: bool, updates: UnboundedSender<Update>) -> Self {
        Self {
            updates: Some(updates),
            ..Self::new(false, quiet)
        }
    }

    pub fn update(&self, update: Update) {
        if let Some(tx) = &self.updates {
            let _ = tx.send(update);
        }
    }

    pub fn render(&mut self, event: &Event) -> Result<(), String> {
        if self.quiet
            && matches!(
                event,
                Event::Started { .. } | Event::Delta { .. } | Event::Finished { .. }
            )
        {
            return Ok(());
        }
        if self.updates.is_some() {
            self.update(Update::Event(event.clone()));
            return Ok(());
        }
        if self.json {
            let mut out = io::stdout().lock();
            serde_json::to_writer(&mut out, event).map_err(|e| e.to_string())?;
            writeln!(out).map_err(|e| e.to_string())?;
            return Ok(());
        }
        match event {
            Event::Started { operation } => eprintln!("{operation}… (Ctrl+C to cancel)"),
            Event::Delta { text } => {
                let mut out = io::stdout().lock();
                write!(out, "{text}")
                    .and_then(|_| out.flush())
                    .map_err(|e| e.to_string())?;
                self.stream_open = true;
            }
            Event::Finished {
                operation,
                elapsed_ms,
            } => eprintln!(
                "{operation} finished in {:.1}s",
                *elapsed_ms as f64 / 1000.0
            ),
            Event::Cancelled { operation } => {
                self.end_stream()?;
                eprintln!("{operation} cancelled. Session retained.");
            }
            Event::Failed { message } => {
                self.end_stream()?;
                eprintln!("Error: {message}");
            }
            Event::Output { kind, data } => {
                if kind == "response" && self.stream_open {
                    self.end_stream()?;
                } else {
                    let text = data
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| serde_json::to_string_pretty(data).unwrap_or_default());
                    writeln!(io::stdout().lock(), "{text}").map_err(|e| e.to_string())?;
                }
            }
        }
        Ok(())
    }

    fn end_stream(&mut self) -> Result<(), String> {
        if self.stream_open {
            writeln!(io::stdout().lock()).map_err(|e| e.to_string())?;
            self.stream_open = false;
        }
        Ok(())
    }
}
