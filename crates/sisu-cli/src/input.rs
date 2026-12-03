//! Prompt editing and persistent input history for the terminal UI.
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use reedline::{
    FileBackedHistory, History, HistoryItem, HistoryItemId, LineBuffer, SearchDirection,
    SearchFilter, SearchQuery,
};

use crate::commands::{Command, command_completions, parse_slash, split_words};

#[derive(Debug, PartialEq, Eq)]
pub enum Submission {
    Prompt(String),
    Command { command: Command, line: String },
    Logs,
    Changes,
}

#[derive(Default)]
struct Draft {
    text: LineBuffer,
    pasted_prefix: bool,
    contains_paste: bool,
    standalone_paste: bool,
}

struct HistoryBrowse {
    original: Draft,
    position: HistoryItemId,
}

pub struct Editor {
    draft: Draft,
    workspace: PathBuf,
    history: FileBackedHistory,
    history_browse: Option<HistoryBrowse>,
    completions: VecDeque<String>,
}

impl Editor {
    pub fn new(history_path: PathBuf, workspace: PathBuf) -> Result<Self, String> {
        let history = FileBackedHistory::with_file(1000, history_path)
            .map_err(|error| format!("Cannot open input history: {error}"))?;
        Ok(Self::with_history(history, workspace))
    }

    fn with_history(history: FileBackedHistory, workspace: PathBuf) -> Self {
        Self {
            draft: Draft::default(),
            workspace,
            history,
            history_browse: None,
            completions: VecDeque::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.draft.text.is_empty()
    }

    pub fn clear(&mut self) {
        self.draft = Draft::default();
        self.history_browse = None;
        self.completions.clear();
    }

    pub fn prefill(&mut self, command: &str) {
        self.clear();
        self.draft.text.set_buffer(command.to_owned());
    }

    pub fn handle_key(
        &mut self,
        key: KeyEvent,
        completions: &[String],
    ) -> Result<Option<Submission>, String> {
        if key.kind == KeyEventKind::Release {
            return Ok(None);
        }
        if key.code != KeyCode::Tab {
            self.completions.clear();
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let text = &mut self.draft.text;
        match key.code {
            KeyCode::Enter if shift || alt => text.insert_str("\n"),
            KeyCode::Enter if key.kind == KeyEventKind::Press => return self.submit(),
            KeyCode::Up if ctrl => self.browse_history(true)?,
            KeyCode::Down if ctrl => self.browse_history(false)?,
            KeyCode::Up if shift => text.move_line_up(),
            KeyCode::Down if shift => text.move_line_down(),
            KeyCode::Left if ctrl || alt => text.move_word_left(),
            KeyCode::Right if ctrl || alt => text.move_word_right(),
            KeyCode::Left => text.move_left(),
            KeyCode::Right => text.move_right(),
            KeyCode::Home if ctrl => text.move_to_start(),
            KeyCode::End if ctrl => text.move_to_end(),
            KeyCode::Home => text.move_to_line_start(),
            KeyCode::End => text.move_to_line_end(),
            KeyCode::Backspace if ctrl || alt => text.delete_word_left(),
            KeyCode::Backspace => text.delete_left_grapheme(),
            KeyCode::Delete => text.delete_right_grapheme(),
            KeyCode::Tab => self.complete(completions),
            KeyCode::Char(ch) if !ctrl && !alt && !ch.is_control() => text.insert_char(ch),
            _ => {}
        }
        if self.is_empty() {
            self.draft.pasted_prefix = false;
            self.draft.contains_paste = false;
            self.draft.standalone_paste = false;
        }
        Ok(None)
    }

    pub fn paste(&mut self, text: String) {
        if !text.is_empty() {
            self.completions.clear();
            let text = text.replace("\r\n", "\n").replace('\r', "\n");
            let line = text.strip_suffix('\n').unwrap_or(&text);
            let single_line = !line.contains('\n');
            let draft = self.draft.text.get_buffer();
            let in_command = self.draft.text.insertion_point() > 0
                && !self.draft.pasted_prefix
                && draft.starts_with('/')
                && !draft.starts_with("//")
                && !draft.contains('\n');
            // Copied commands and their arguments can carry one final clipboard newline.
            self.draft.standalone_paste = self.is_empty() && single_line;
            let strip_final_newline =
                self.draft.standalone_paste && line.starts_with('/') || single_line && in_command;
            let insertion = if strip_final_newline {
                line
            } else {
                self.draft.pasted_prefix |= self.draft.text.insertion_point() == 0;
                &text
            };
            self.draft.contains_paste = true;
            self.draft.text.insert_str(insertion);
        }
    }

    fn submit(&mut self) -> Result<Option<Submission>, String> {
        let text = self.draft.text.get_buffer();
        if text.trim().is_empty() {
            return Ok(None);
        }
        let submission = if self.draft.standalone_paste
            && let Some(path) = pasted_workspace(&self.workspace, text)
        {
            let argument = path.to_string_lossy();
            let separator = if argument.starts_with('-') { " --" } else { "" };
            let line = format!("/open{separator} {}", quote_path(&argument));
            Submission::Command {
                command: Command::Open { path },
                line,
            }
        } else if !self.draft.pasted_prefix
            && !text.contains('\n')
            && text.starts_with('/')
            && !text.starts_with("//")
        {
            match text.trim_end() {
                "/send" => return Err("Enter a prompt before submitting it.".into()),
                "/logs" => Submission::Logs,
                "/changes" => Submission::Changes,
                line => Submission::Command {
                    command: parse_slash(line)?,
                    line: line.to_owned(),
                },
            }
        } else {
            let mut prompt = text;
            if !self.draft.contains_paste
                && let Some((body, last_line)) = text.rsplit_once('\n')
                && last_line.trim_end() == "/send"
                && !inside_fence(body)
            {
                if body.trim().is_empty() {
                    return Err("Enter a prompt before submitting it.".into());
                }
                prompt = body;
            }
            if !self.draft.pasted_prefix && prompt.starts_with("//") {
                prompt = &prompt[1..];
            }
            Submission::Prompt(prompt.to_owned())
        };
        let history_entry = match &submission {
            Submission::Prompt(prompt) if prompt.starts_with('/') && !prompt.contains('\n') => {
                format!("/{prompt}")
            }
            Submission::Prompt(prompt) => prompt.clone(),
            Submission::Command { line, .. } => line.clone(),
            Submission::Logs | Submission::Changes => text.to_owned(),
        };
        self.history
            .save(HistoryItem::from_command_line(history_entry))
            .map_err(|error| format!("Cannot record input history: {error}"))?;
        self.clear();
        Ok(Some(submission))
    }

    fn browse_history(&mut self, backwards: bool) -> Result<(), String> {
        if !backwards && self.history_browse.is_none() {
            return Ok(());
        }
        let mut query = SearchQuery::last_with_search(SearchFilter::anything(None));
        query.start_id = self.history_browse.as_ref().map(|browse| browse.position);
        if !backwards {
            query.direction = SearchDirection::Forward;
        }
        let mut matches = self
            .history
            .search(query)
            .map_err(|error| format!("Cannot read input history: {error}"))?;
        let Some(HistoryItem {
            id: Some(position),
            command_line: entry,
            ..
        }) = matches.pop()
        else {
            if !backwards && let Some(browse) = self.history_browse.take() {
                self.draft = browse.original;
            }
            return Ok(());
        };
        let multiline = entry.contains('\n');
        let mut draft = Draft {
            pasted_prefix: multiline,
            contains_paste: multiline,
            ..Draft::default()
        };
        draft.text.set_buffer(entry);
        if let Some(browse) = &mut self.history_browse {
            browse.position = position;
            self.draft = draft;
        } else {
            self.history_browse = Some(HistoryBrowse {
                original: std::mem::replace(&mut self.draft, draft),
                position,
            });
        }
        Ok(())
    }

    fn complete(&mut self, extra: &[String]) {
        let input = self.draft.text.get_buffer();
        if !input.starts_with('/')
            || self.draft.pasted_prefix
            || self.draft.text.insertion_point() != input.len()
            || input.contains('\n')
        {
            return;
        }
        if self.completions.is_empty() {
            let mut candidates: Vec<_> = command_completions()
                .into_iter()
                .chain(["/logs".into(), "/changes".into()])
                .chain(extra.iter().cloned())
                .filter(|candidate| candidate.starts_with(input))
                .collect();
            if let Some(path_prefix) = input.strip_prefix("/context add ") {
                candidates.extend(path_completions(&self.workspace, path_prefix));
            }
            candidates.sort();
            candidates.dedup();
            self.completions = candidates.into();
        }
        if let Some(next) = self.completions.pop_front() {
            self.draft.text.set_buffer(next.clone());
            self.completions.push_back(next);
        }
    }

    pub fn rows(&self) -> u16 {
        (self.draft.text.get_buffer().split('\n').take(4).count()) as u16
    }

    pub fn render(
        &self,
        frame: &mut Frame,
        area: Rect,
        active: bool,
        accent: Style,
        muted: Style,
        placeholder: &str,
    ) {
        if area.is_empty() {
            return;
        }
        let marker = if active { accent } else { muted };
        frame.render_widget(Line::styled("›", marker), Rect::new(area.x, area.y, 1, 1));
        if area.width < 3 {
            return;
        }
        let inner = Rect::new(area.x + 2, area.y, area.width - 2, area.height);
        if self.is_empty() {
            frame.render_widget(Line::styled(placeholder, muted), inner);
            if active {
                frame.set_cursor_position((inner.x, inner.y));
            }
            return;
        }

        let text = self.draft.text.get_buffer();
        let before_cursor = &text[..self.draft.text.insertion_point()];
        let (_, prefix) = before_cursor
            .rsplit_once('\n')
            .unwrap_or(("", before_cursor));
        let column = Line::raw(render_text(prefix)).width();
        let row = self.draft.text.line();
        let top = row.saturating_sub(usize::from(inner.height - 1));
        let left = column.saturating_sub(usize::from(inner.width - 1));
        let visible: Vec<_> = text
            .split('\n')
            .skip(top)
            .take(usize::from(inner.height))
            .map(|line| Line::raw(pan_left(render_text(line), left)))
            .collect();
        frame.render_widget(Paragraph::new(visible), inner);
        if active {
            frame.set_cursor_position((
                inner.x + (column - left) as u16,
                inner.y + (row - top) as u16,
            ));
        }
    }
}

fn pasted_workspace(workspace: &Path, input: &str) -> Option<PathBuf> {
    let input = input.strip_suffix('\n').unwrap_or(input);
    let text = input.trim();
    if input.contains(['\n', '\0']) || text.starts_with("//") {
        return None;
    }
    let first = text.split_whitespace().next()?;
    if first.starts_with('/')
        && (matches!(first, "/logs" | "/changes" | "/cd")
            || command_completions().iter().any(|command| command == first))
    {
        return None;
    }

    if workspace.join(input).is_dir() {
        return Some(input.into());
    }
    let literal = match text.as_bytes() {
        [quote @ (b'\'' | b'"'), .., end] if quote == end => &text[1..text.len() - 1],
        _ => text,
    };
    if literal != input && !literal.is_empty() && workspace.join(literal).is_dir() {
        return Some(literal.into());
    }
    let words = split_words(text).ok();
    let path = match words.as_deref() {
        Some([word]) if !word.is_empty() => word.as_str(),
        _ => text,
    };
    // Let clearly rooted paths reach the worker even when they are missing.
    // A one-word unknown slash command still gets the command parser's error.
    if path.starts_with("./")
        || path.starts_with("../")
        || path.starts_with("~/")
        || (Path::new(path).is_absolute()
            && (!path.starts_with('/') || path.trim_start_matches('/').contains('/')))
        || workspace.join(path).is_dir()
    {
        Some(path.into())
    } else {
        None
    }
}

fn quote_path(path: &str) -> String {
    format!("'{}'", path.replace('\'', "'\\''"))
}

fn path_completions(workspace: &Path, typed: &str) -> Vec<String> {
    let typed = typed.trim_matches(['\'', '"']);
    let requested = Path::new(typed);
    let (parent, partial) = if typed.ends_with('/') || typed.is_empty() {
        (requested, "")
    } else {
        (
            requested.parent().unwrap_or_else(|| Path::new("")),
            requested.file_name().and_then(|s| s.to_str()).unwrap_or(""),
        )
    };
    let Ok(directory) = workspace.join(parent).canonicalize() else {
        return Vec::new();
    };
    if !directory.starts_with(workspace) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            if !name.starts_with(partial) || name == ".sisu" || name == ".git" {
                return None;
            }
            let mut path = parent.join(name).to_string_lossy().into_owned();
            if entry.file_type().ok()?.is_dir() {
                path.push('/');
            }
            Some(format!("/context add {}", quote_path(&path)))
        })
        .take(100)
        .collect()
}

fn render_text(text: &str) -> String {
    let mut rendered = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch == '\t' {
            rendered.push_str("    ");
        } else if !ch.is_control() {
            rendered.push(ch);
        }
    }
    rendered
}

fn pan_left(text: String, mut columns: usize) -> String {
    if columns == 0 {
        return text;
    }
    let mut start = 0;
    for grapheme in Span::raw(text.as_str()).styled_graphemes(Style::default()) {
        let width = Span::raw(grapheme.symbol).width();
        start += grapheme.symbol.len();
        if width >= columns {
            // Pad a partially clipped wide glyph so the cursor stays aligned with the text.
            let mut visible = " ".repeat(width - columns);
            visible.push_str(&text[start..]);
            return visible;
        }
        columns -= width;
    }
    String::new()
}

fn inside_fence(text: &str) -> bool {
    let mut fence = None;
    for line in text.lines() {
        let line = line.trim_start();
        if let Some(marker @ (b'`' | b'~')) = line.as_bytes().first().copied() {
            let width = line.bytes().take_while(|byte| *byte == marker).count();
            if width < 3 {
                continue;
            }
            if fence.is_some_and(|(open, minimum)| open == marker && width >= minimum)
                && line[width..].trim().is_empty()
            {
                fence = None;
            } else if fence.is_none() {
                fence = Some((marker, width));
            }
        }
    }
    fence.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn editor() -> Editor {
        Editor::with_history(FileBackedHistory::new(8).unwrap(), PathBuf::new())
    }

    fn key(editor: &mut Editor, code: KeyCode) {
        assert_eq!(
            editor
                .handle_key(KeyEvent::new(code, KeyModifiers::NONE), &[])
                .unwrap(),
            None
        );
    }

    #[test]
    fn a_single_pasted_slash_command_runs_on_enter() {
        let mut editor = editor();
        editor.draft.text.set_buffer("/status  ".into());
        assert_eq!(
            editor.submit().unwrap(),
            Some(Submission::Command {
                command: Command::Status,
                line: "/status".into(),
            })
        );
        for ending in ["", "\n", "\r\n"] {
            let line = "/create python-demo --template python";
            editor.paste(format!("{line}{ending}"));
            assert_eq!(editor.draft.text.get_buffer(), line);
            assert_eq!(
                editor
                    .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &[])
                    .unwrap(),
                Some(Submission::Command {
                    command: Command::Create {
                        path: "python-demo".into(),
                        template: "python".into()
                    },
                    line: line.into(),
                })
            );
        }
    }

    #[test]
    fn a_pasted_session_id_with_a_clipboard_newline_completes_the_command() {
        let mut editor = editor();
        editor.prefill("/resume ");
        editor.paste("test-session\r\n".into());
        assert_eq!(
            editor
                .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &[])
                .unwrap(),
            Some(Submission::Command {
                command: Command::Resume {
                    id: "test-session".into(),
                },
                line: "/resume test-session".into(),
            })
        );

        editor.prefill("/resume ");
        editor.paste("first\nsecond\n".into());
        assert_eq!(
            editor.submit().unwrap(),
            Some(Submission::Prompt("/resume first\nsecond\n".into()))
        );

        editor.prefill("//resume ");
        editor.paste("test-session\r\n".into());
        assert_eq!(
            editor.submit().unwrap(),
            Some(Submission::Prompt("/resume test-session\n".into()))
        );
    }

    #[test]
    fn pasted_project_paths_open_on_enter_and_can_be_recalled() {
        let workspace = std::env::temp_dir().join(format!("sisu-paste-{}", std::process::id()));
        let relative = PathBuf::from("my project");
        let absolute = workspace.join(&relative);
        let backslashes = PathBuf::from(r"some\project\directory");
        fs::create_dir_all(&absolute).unwrap();
        fs::create_dir_all(workspace.join(&backslashes)).unwrap();
        fs::create_dir_all(workspace.join("-demo")).unwrap();
        let mut editor =
            Editor::with_history(FileBackedHistory::new(8).unwrap(), workspace.clone());

        for (text, path) in [
            ("my project\r\n".to_owned(), relative.clone()),
            ("my\\ project".to_owned(), relative.clone()),
            (absolute.display().to_string(), absolute.clone()),
            (quote_path(&absolute.to_string_lossy()), absolute),
            (format!("\"{}\"", backslashes.display()), backslashes),
            ("~/another project".to_owned(), "~/another project".into()),
        ] {
            editor.paste(text);
            let line = format!("/open {}", quote_path(&path.to_string_lossy()));
            let expected = Some(Submission::Command {
                command: Command::Open { path },
                line,
            });
            assert_eq!(
                editor
                    .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &[])
                    .unwrap(),
                expected
            );
            editor.browse_history(true).unwrap();
            assert_eq!(editor.submit().unwrap(), expected);
        }

        editor.paste("-demo".into());
        let expected = Some(Submission::Command {
            command: Command::Open {
                path: "-demo".into(),
            },
            line: "/open -- '-demo'".into(),
        });
        assert_eq!(editor.submit().unwrap(), expected);
        editor.browse_history(true).unwrap();
        assert_eq!(editor.submit().unwrap(), expected);

        editor.paste("/sttus".into());
        assert!(
            editor
                .submit()
                .unwrap_err()
                .contains("unrecognized subcommand")
        );
        fs::remove_dir_all(workspace).unwrap();
    }

    #[test]
    fn multiline_and_escaped_pastes_remain_literal() {
        let mut editor = editor();
        editor.paste("//exit".into());
        assert_eq!(
            editor.submit().unwrap(),
            Some(Submission::Prompt("/exit".into()))
        );
        editor.paste("/create python-demo --template python\n/exit".into());
        assert_eq!(
            editor.submit().unwrap(),
            Some(Submission::Prompt(
                "/create python-demo --template python\n/exit".into()
            ))
        );
        editor.paste("  print('hi')  \r\n/exit\r\n/send".into());
        assert_eq!(
            editor.submit().unwrap(),
            Some(Submission::Prompt("  print('hi')  \n/exit\n/send".into()))
        );
    }

    #[test]
    fn screen_commands_can_be_completed_or_pasted() {
        let mut editor = editor();
        editor.draft.text.set_buffer("/log".into());
        key(&mut editor, KeyCode::Tab);
        assert_eq!(editor.submit().unwrap(), Some(Submission::Logs));
        editor.draft.text.set_buffer("/changes ".into());
        assert_eq!(editor.submit().unwrap(), Some(Submission::Changes));
        editor.paste("/changes".into());
        assert_eq!(editor.submit().unwrap(), Some(Submission::Changes));
    }

    #[test]
    fn composer_pans_at_exact_width_without_splitting_a_wide_glyph() {
        let mut editor = editor();
        editor.draft.text.set_buffer("🧭ab".into());
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(6, 1)).unwrap();
        let style = Style::default();
        terminal
            .draw(|frame| {
                let area = frame.area();
                editor.render(frame, area, true, style, style, "");
            })
            .unwrap();
        terminal
            .backend()
            .assert_buffer(&ratatui::buffer::Buffer::with_lines(["›  ab "]));
        assert_eq!(
            terminal.get_cursor_position().unwrap(),
            ratatui::layout::Position::new(5, 0)
        );
    }

    #[test]
    fn legacy_multiline_send_leaves_fenced_content_literal() {
        let mut editor = editor();
        editor.draft.text.set_buffer("  content  \n/send".into());
        assert_eq!(
            editor.submit().unwrap(),
            Some(Submission::Prompt("  content  ".into()))
        );
        editor.draft.text.set_buffer("```\n/send".into());
        assert_eq!(
            editor.submit().unwrap(),
            Some(Submission::Prompt("```\n/send".into()))
        );
    }

    #[test]
    fn invalid_commands_leave_the_current_draft_editable() {
        let mut editor = editor();
        editor.draft.text.set_buffer("/invalid".into());
        assert!(editor.submit().is_err());
        assert_eq!(editor.draft.text.get_buffer(), "/invalid");
        key(&mut editor, KeyCode::Home);
        key(&mut editor, KeyCode::Char('/'));
        assert_eq!(
            editor.submit().unwrap(),
            Some(Submission::Prompt("/invalid".into()))
        );
    }

    #[test]
    fn edits_graphemes_and_preserves_a_draft_while_browsing_history() {
        let mut editor = editor();
        editor.paste("e\u{301}🧭".into());
        key(&mut editor, KeyCode::Left);
        key(&mut editor, KeyCode::Backspace);
        assert_eq!(
            editor.submit().unwrap(),
            Some(Submission::Prompt("🧭".into()))
        );
        editor.paste("keep this".into());
        editor.browse_history(true).unwrap();
        assert_eq!(editor.draft.text.get_buffer(), "🧭");
        editor.browse_history(false).unwrap();
        assert_eq!(editor.draft.text.get_buffer(), "keep this");
    }
}
