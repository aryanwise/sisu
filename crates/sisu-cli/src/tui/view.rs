use std::path::Path;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Paragraph, Wrap};

use super::{Changes, EntryKind, Phase, Screen, Scroll, TokenCount, Transcript, Ui};
use crate::session::Mode;

impl Ui {
    pub(super) fn draw(&mut self, frame: &mut Frame<'_>) {
        let size = frame.area();
        let palette = Palette::new(self.no_color);
        frame.render_widget(Block::default().style(palette.canvas), size);
        let area = size.inner(Margin {
            horizontal: if size.width >= 48 { 2 } else { 1 },
            vertical: u16::from(size.height >= 12),
        });
        let frame_header = area.width >= 42 && area.height >= 12;
        let [header, _, body] = Layout::vertical([
            Constraint::Length(if frame_header { 4 } else { 2 }),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
        .areas(area);
        self.draw_header(frame, header, palette, frame_header);
        let footer = self.footer();
        match self.view {
            Screen::Conversation => self.draw_conversation(frame, body, palette, footer),
            Screen::Help => self.draw_help(frame, body, palette, footer),
            Screen::Logs => {
                let lines = if self.log.is_empty() {
                    Text::styled(
                        "Start a build or run /check to see activity here.",
                        palette.muted,
                    )
                } else {
                    Text::raw(self.log.as_str())
                };
                draw_document(frame, body, lines, &mut self.log_scroll, footer, palette);
            }
            Screen::Changes => {
                let lines = change_lines(&self.changes, palette);
                draw_document(
                    frame,
                    body,
                    Text::from(lines),
                    &mut self.change_scroll,
                    footer,
                    palette,
                );
            }
        }
    }

    fn draw_help(&mut self, frame: &mut Frame<'_>, area: Rect, palette: Palette, footer: Footer) {
        if let Some(detail) = &self.help {
            let mut lines = vec![
                Line::styled(format!("/{}", detail.title), palette.accent),
                Line::default(),
            ];
            lines.extend(detail.text.lines().map(Line::raw));
            draw_document(
                frame,
                area,
                Text::from(lines),
                &mut self.help_scroll,
                footer,
                palette,
            );
            return;
        }

        let [content, footer_area] = Layout::vertical([
            Constraint::Min(0),
            Constraint::Length(footer.height(area.width)),
        ])
        .areas(area);
        if !content.is_empty() {
            let (lines, selected) = help_lines(palette, self.help_selection);
            let wrap = Wrap { trim: false };
            let first = Paragraph::new(lines[..selected].to_vec())
                .wrap(wrap)
                .line_count(content.width);
            let selection_height = Paragraph::new(lines[selected].clone())
                .wrap(wrap)
                .line_count(content.width);
            let paragraph = Paragraph::new(lines).wrap(wrap);
            let height = usize::from(content.height);
            let scroll = &mut self.help_scroll;
            let min = first
                .saturating_add(selection_height.min(height))
                .saturating_sub(height);
            if self.help_selection == help_command_count() - 1 {
                // Show as many keyboard shortcuts as fit below the last command.
                scroll.offset = first;
            } else {
                scroll.offset = scroll.offset.clamp(min, first);
            }
            let offset = scroll.position(paragraph.line_count(content.width), content.height);
            let row = first.saturating_sub(usize::from(offset)) as u16;
            let bar = Rect::new(
                content.x,
                content.y + row,
                content.width,
                (selection_height as u16).min(content.height - row),
            );
            frame.render_widget(Block::default().style(palette.selected), bar);
            frame.render_widget(paragraph.scroll((offset, 0)), content);
        }
        footer.draw(frame, footer_area, palette.muted);
    }

    fn draw_header(&self, frame: &mut Frame<'_>, area: Rect, palette: Palette, framed: bool) {
        let [top, settings] = Layout::vertical([
            Constraint::Length(if framed { 3 } else { 1 }),
            Constraint::Length(1),
        ])
        .areas(area);
        let (phase, phase_style) = match self.phase {
            Phase::Idle => ("Idle", palette.muted),
            Phase::Running => (self.activity, palette.accent),
            Phase::Slicing => ("Slicing", palette.accent),
            Phase::Repairing => ("Repairing", palette.accent),
            Phase::Done => ("Done", palette.success),
            Phase::Error => ("Error", palette.error),
        };
        let mode = match self.mode {
            Mode::Chat => "Chat",
            Mode::Plan => "Plan",
            Mode::Build => "Build",
        };
        let view = match self.view {
            Screen::Conversation => mode,
            Screen::Help => "Help",
            Screen::Logs => "Logs",
            Screen::Changes => "Changes",
        };
        let title = Line::from(vec![
            Span::styled("› sisu", palette.accent),
            Span::styled("  ·  ", palette.muted),
            Span::styled(view, palette.strong),
        ]);
        let [identity, rule, status] = Layout::horizontal([
            Constraint::Length((title.width() + if framed { 4 } else { 0 }) as u16),
            Constraint::Min(0),
            Constraint::Length((phase.len() + 2).min(top.width as usize / 3) as u16),
        ])
        .areas(top);
        let middle = |rect: Rect| {
            Rect::new(
                rect.x,
                rect.y + rect.height / 2,
                rect.width,
                rect.height.min(1),
            )
        };
        if framed {
            let badge = Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(palette.rule);
            let content = badge.inner(identity).inner(Margin {
                horizontal: 1,
                vertical: 0,
            });
            frame.render_widget(badge, identity);
            frame.render_widget(title, content);
            frame.render_widget(
                Line::styled("─".repeat(rule.width as usize), palette.rule),
                middle(rule),
            );
        } else {
            frame.render_widget(title, identity);
        }
        frame.render_widget(
            Line::styled(phase, phase_style).right_aligned(),
            middle(status),
        );

        let model = if self.model.is_empty() {
            "—"
        } else {
            self.model.as_str()
        };
        let model = if self.view == Screen::Conversation {
            model.to_owned()
        } else {
            format!("{mode}  ·  {model}")
        };
        let [directory, model_area] = Layout::horizontal([
            Constraint::Min(0),
            Constraint::Length(
                (Line::raw(&model).width() + 3).min(settings.width as usize / 2) as u16,
            ),
        ])
        .areas(settings);
        let workspace =
            workspace_label(&self.workspace, directory.width.saturating_sub(2) as usize);
        frame.render_widget(Line::styled(workspace, palette.file), directory);
        frame.render_widget(
            Line::styled(model, palette.muted).right_aligned(),
            model_area,
        );
    }

    fn footer(&self) -> Footer {
        let can_insert = self.ready && self.started.is_none();
        let keys = match self.view {
            Screen::Conversation => "/help   Ctrl+L logs   Ctrl+T changes   Ctrl+D quit",
            Screen::Help => match (&self.help, can_insert) {
                (None, true) => "↑↓ select   Enter insert   Esc back   Ctrl+D quit",
                (None, false) => "↑↓ select   Esc back   Ctrl+D quit",
                (Some(detail), true) if detail.draft.is_some() => {
                    "↑↓ scroll   Enter insert   Esc back   Ctrl+D quit"
                }
                _ => "Esc back   ↑↓ scroll   Ctrl+D quit",
            },
            _ => "Esc back   ↑↓ scroll   Ctrl+D quit",
        };
        let retry = if self.retried { " · retries" } else { "" };
        let mut usage = format!(
            "Tokens  {} in  {} out  /  {}{retry}",
            TokenCount::label(self.prompt_tokens),
            TokenCount::label(self.completion_tokens),
            self.context_limit,
        );
        if self.started.is_some() || !self.duration.is_zero() {
            usage.push_str(&format!(" · {:.1}s", self.elapsed().as_secs_f64()));
        }
        Footer { keys, usage }
    }

    fn draw_conversation(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        palette: Palette,
        footer: Footer,
    ) {
        if area.is_empty() {
            return;
        }
        let transcript = transcript_lines(&self.transcript, palette);
        let paragraph = Paragraph::new(Text::from(transcript)).wrap(Wrap { trim: false });
        let lines = paragraph.line_count(area.width);
        let keys_height = footer.height(area.width);
        let editor_height = self
            .editor
            .rows()
            .min(area.height.saturating_sub(keys_height + 1).max(1));
        let remaining = area.height.saturating_sub(editor_height + keys_height + 2);
        let transcript_height = lines.min(remaining as usize) as u16;
        let [thread, _, rule, composer, keys, _] = Layout::vertical([
            Constraint::Length(transcript_height),
            Constraint::Length(u16::from(transcript_height > 0)),
            Constraint::Length(1),
            Constraint::Length(editor_height),
            Constraint::Length(keys_height),
            Constraint::Min(0),
        ])
        .areas(area);
        if !thread.is_empty() {
            let offset = self.transcript_scroll.position(lines, thread.height);
            frame.render_widget(paragraph.scroll((offset, 0)), thread);
        }
        frame.render_widget(
            Line::styled("─".repeat(rule.width as usize), palette.rule),
            rule,
        );
        let placeholder = if self.started.is_some() {
            "Esc cancels the request"
        } else {
            match self.mode {
                Mode::Chat => "Enter a prompt or paste a project path",
                Mode::Plan => "Describe what you want to plan",
                Mode::Build => "Describe what to build · writes to this workspace",
            }
        };
        self.editor.render(
            frame,
            composer,
            self.ready && self.started.is_none(),
            palette.accent,
            palette.muted,
            placeholder,
        );
        footer.draw(frame, keys, palette.muted);
    }
}

#[derive(Clone, Copy)]
struct Palette {
    canvas: Style,
    strong: Style,
    accent: Style,
    selected: Style,
    muted: Style,
    rule: Style,
    tool: Style,
    file: Style,
    success: Style,
    error: Style,
    added: Style,
    removed: Style,
}

impl Palette {
    fn new(no_color: bool) -> Self {
        let plain = Style::default();
        let strong = plain.add_modifier(Modifier::BOLD);
        let color = |style: Style, hue| if no_color { style } else { style.fg(hue) };
        let slate = Color::Rgb(28, 37, 45);
        let amber = Color::Rgb(241, 181, 120);
        let green = Color::Rgb(133, 216, 162);
        let red = Color::Rgb(241, 150, 153);
        Self {
            canvas: if no_color {
                plain
            } else {
                plain.fg(Color::Rgb(226, 234, 239)).bg(slate)
            },
            strong,
            accent: color(strong, amber),
            selected: if no_color {
                strong.add_modifier(Modifier::REVERSED)
            } else {
                strong.fg(slate).bg(amber)
            },
            muted: color(plain, Color::Rgb(166, 181, 193)),
            rule: color(plain, Color::Rgb(92, 113, 127)),
            tool: color(strong, Color::Rgb(117, 217, 202)),
            file: color(plain, Color::Rgb(199, 177, 253)),
            success: color(strong, green),
            error: color(strong, red),
            added: color(plain, green),
            removed: color(plain, red),
        }
    }
}

fn transcript_lines(transcript: &Transcript, palette: Palette) -> Vec<Line<'_>> {
    let mut lines = Vec::new();
    let mut previous_activity = false;
    for entry in &transcript.entries {
        let activity = matches!(
            entry.kind,
            EntryKind::Progress | EntryKind::File | EntryKind::Success
        );
        if !lines.is_empty() && !(previous_activity && activity) {
            lines.push(Line::default());
        }
        previous_activity = activity;
        let mut text = entry.text.lines();
        match entry.kind {
            EntryKind::User => lines.push(Line::styled("you", palette.strong)),
            EntryKind::Reply => lines.push(Line::styled("sisu", palette.accent)),
            EntryKind::Plan => lines.push(Line::styled("plan", palette.accent)),
            EntryKind::Error => lines.push(Line::styled("error", palette.error)),
            EntryKind::Result => {}
            EntryKind::Command => lines.push(Line::from(vec![
                Span::styled("›  ", palette.accent),
                Span::raw(text.next().unwrap_or_default()),
            ])),
            EntryKind::Progress => lines.push(Line::from(vec![
                Span::styled("[TOOL]  ", palette.tool),
                Span::raw(text.next().unwrap_or_default()),
            ])),
            EntryKind::File => lines.push(Line::from(vec![
                Span::styled("[FILE]  ", palette.file),
                Span::styled(text.next().unwrap_or_default(), palette.file),
            ])),
            EntryKind::Success => lines.push(Line::from(vec![
                Span::styled("[✓]  ", palette.success),
                Span::raw(text.next().unwrap_or_default()),
            ])),
        }
        lines.extend(text.map(Line::raw));
    }
    lines
}

fn draw_document(
    frame: &mut Frame<'_>,
    area: Rect,
    text: Text<'_>,
    scroll: &mut Scroll,
    bar: Footer,
    palette: Palette,
) {
    let [content, footer] = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(bar.height(area.width)),
    ])
    .areas(area);
    if !content.is_empty() {
        let paragraph = Paragraph::new(text).wrap(Wrap { trim: false });
        let offset = scroll.position(paragraph.line_count(content.width), content.height);
        frame.render_widget(paragraph.scroll((offset, 0)), content);
    }
    bar.draw(frame, footer, palette.muted);
}

struct Footer {
    keys: &'static str,
    usage: String,
}

impl Footer {
    fn height(&self, width: u16) -> u16 {
        if self.fits_line(width) {
            1
        } else {
            self.stacked(Style::default()).line_count(width) as u16
        }
    }

    fn fits_line(&self, width: u16) -> bool {
        Line::raw(self.keys).width() + Line::raw(&self.usage).width() + 4 <= width as usize
    }

    fn stacked(&self, style: Style) -> Paragraph<'_> {
        Paragraph::new(vec![
            Line::styled(self.keys, style),
            Line::styled(&self.usage, style),
        ])
        .wrap(Wrap { trim: true })
    }

    fn draw(&self, frame: &mut Frame<'_>, area: Rect, style: Style) {
        if self.fits_line(area.width) {
            let [keys, usage] = Layout::horizontal([
                Constraint::Min(0),
                Constraint::Length(Line::raw(&self.usage).width() as u16),
            ])
            .areas(area);
            frame.render_widget(Line::styled(self.keys, style), keys);
            frame.render_widget(Line::styled(&self.usage, style).right_aligned(), usage);
        } else {
            frame.render_widget(self.stacked(style), area);
        }
    }
}

fn workspace_label(path: &Path, width: usize) -> String {
    let full = super::clean_title(&path.to_string_lossy());
    if Line::raw(&full).width() <= width {
        return full;
    }
    path.file_name().map_or_else(
        || full,
        |name| format!("…/{}", super::clean_title(&name.to_string_lossy())),
    )
}

fn change_lines(changes: &Changes, palette: Palette) -> Vec<Line<'_>> {
    if let Some(diff) = &changes.checkpoint_diff {
        if diff.is_empty() {
            return vec![Line::styled(
                "No changes since this checkpoint.",
                palette.muted,
            )];
        }
        return diff
            .lines()
            .map(|line| {
                let style = match line.as_bytes().first() {
                    Some(b'+') => palette.added,
                    Some(b'-') => palette.removed,
                    _ => palette.muted,
                };
                Line::styled(line, style)
            })
            .collect();
    }
    let mut lines = Vec::new();
    if !changes.applied.is_empty() {
        lines.push(Line::styled("Applied by Sisu", palette.success));
        lines.extend(changes.applied.iter().map(|file| {
            Line::from(vec![
                Span::styled("✓  ", palette.success),
                Span::styled(file, palette.file),
            ])
        }));
        lines.push(Line::default());
    }
    for patch in changes.proposals.iter().rev() {
        lines.push(Line::from(vec![
            Span::styled("[FILE]", palette.file),
            Span::raw("  Proposed edit  ·  "),
            Span::styled(&patch.file, palette.file),
        ]));
        let removed = patch.before.lines().collect::<Vec<_>>();
        let added = patch.after.lines().collect::<Vec<_>>();
        let shared_start = removed
            .iter()
            .zip(&added)
            .take_while(|(before, after)| before == after)
            .count();
        let shared_end = removed[shared_start..]
            .iter()
            .rev()
            .zip(added[shared_start..].iter().rev())
            .take_while(|(before, after)| before == after)
            .count();
        for (marker, code, style) in [
            (
                "− ",
                &removed[shared_start..removed.len() - shared_end],
                palette.removed,
            ),
            (
                "+ ",
                &added[shared_start..added.len() - shared_end],
                palette.added,
            ),
        ] {
            lines.extend(
                code.iter()
                    .map(|line| Line::styled(format!("{marker}{line}"), style)),
            );
        }
        if shared_start == removed.len() && shared_start == added.len() {
            lines.push(Line::styled("No line changes", palette.muted));
        }
        lines.push(Line::default());
    }
    if let Some((target, snippet)) = &changes.target {
        lines.push(Line::styled(target, palette.file));
        lines.extend(snippet.lines().map(Line::raw));
    }
    if lines.is_empty() {
        lines.push(Line::styled(
            "Build or run /check --repair to see proposals, AST slices, and applied edits.",
            palette.muted,
        ));
    }
    lines
}

type HelpCommand = (&'static str, &'static str, &'static str);

const HELP_SECTIONS: &[(&str, &[HelpCommand])] = &[
    (
        "Work",
        &[
            (
                "/chat",
                " <prompt>",
                "Discuss the workspace and saved context",
            ),
            (
                "/plan",
                " [goal]",
                "Generate milestones or show your saved plan",
            ),
            ("/plan load", " <path>", "Import a local JSON plan"),
            ("/plan validate", "", "Validate the saved plan"),
            (
                "/run --preview",
                "",
                "Review the saved plan and its workspace check",
            ),
            (
                "/run",
                " [id]",
                "Execute the saved plan or one eligible milestone",
            ),
            (
                "/retry",
                " [id]",
                "Retry work from a failed or interrupted build",
            ),
            (
                "/build",
                " [--command <check>] <goal>",
                "Build the goal directly and repair failed checks",
            ),
            ("/build --use-plan", "", "Execute the saved plan"),
            (
                "/mode",
                " [chat|plan|build]",
                "Choose how plain prompts are submitted",
            ),
            (
                "/check",
                " [--repair]",
                "Check the workspace, optionally applying and verifying a repair",
            ),
            (
                "/repair",
                " [goal]",
                "Fix a failing check using the optional goal and local source",
            ),
            (
                "/init",
                "",
                "Create workspace configuration and repair state",
            ),
            (
                "/create",
                " <path> --template <name>",
                "Create and open a project with a rust, python, or typescript template",
            ),
            (
                "/open",
                " <path>",
                "Switch to an existing project directory or paste its path into the composer",
            ),
        ],
    ),
    (
        "Inspect",
        &[
            (
                "/logs",
                "",
                "Open check output, errors, model activity, and retries",
            ),
            (
                "/changes",
                "",
                "Open the failing AST slice and proposed or applied changes",
            ),
            (
                "/diff",
                " [checkpoint]",
                "Inspect saved file changes or compare a Git checkpoint",
            ),
            ("/checkpoint", " [label]", "Save a Git checkpoint"),
            (
                "/restore",
                " [id]",
                "Preview a restore. Use /help restore for apply options",
            ),
            (
                "/status",
                "",
                "Show the current session and operation status",
            ),
            ("/sandbox", "", "Inspect execution isolation capabilities"),
            ("/help", " <command>", "Show the arguments for a command"),
        ],
    ),
    (
        "Configure",
        &[
            (
                "/model",
                " [name]",
                "Show or replace the active model for this invocation",
            ),
            (
                "/models",
                "",
                "List models installed at the Ollama endpoint",
            ),
            (
                "/config",
                "",
                "Show the model, endpoint, context window, and timeout",
            ),
            ("/context", "", "Show files included in chat and planning"),
            (
                "/context add",
                " <file>",
                "Include a file in chat and planning",
            ),
            (
                "/context remove",
                " <file>",
                "Remove a file from the active context",
            ),
            ("/doctor", "", "Check provider and model availability"),
        ],
    ),
    (
        "Sessions",
        &[
            (
                "/sessions",
                "",
                "List saved conversations in this workspace",
            ),
            ("/resume", " <id>", "Reopen a saved conversation"),
            ("/new", "", "Start a fresh conversation"),
            ("/clear", "", "Clear the visible conversation and logs"),
            ("/cancel", "", "Cancel an input draft"),
            ("/exit", "", "Save and exit"),
        ],
    ),
];

pub(super) fn help_command_count() -> usize {
    HELP_SECTIONS
        .iter()
        .map(|(_, commands)| commands.len())
        .sum()
}

pub(super) fn help_command(index: usize) -> String {
    let command = HELP_SECTIONS
        .iter()
        .flat_map(|(_, commands)| commands.iter())
        .nth(index)
        .expect("help selection is in range");
    help_draft(command)
}

pub(super) fn help_command_named(name: &str) -> Option<String> {
    HELP_SECTIONS
        .iter()
        .flat_map(|(_, commands)| commands.iter())
        .find(|(command, _, _)| command.strip_prefix('/') == Some(name))
        .map(help_draft)
}

fn help_draft((command, arguments, _): &HelpCommand) -> String {
    if arguments.is_empty() {
        (*command).to_owned()
    } else {
        format!("{command} ")
    }
}

fn help_lines(palette: Palette, selection: usize) -> (Vec<Line<'static>>, usize) {
    let mut lines = Vec::new();
    let mut command_index = 0;
    let mut selected_line = 0;
    for (heading, commands) in HELP_SECTIONS {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        lines.push(Line::styled(*heading, palette.tool));
        for (command, arguments, description) in *commands {
            let label = format!("{command}{arguments}");
            let key = format!("  {label:<26}  ");
            if command_index == selection {
                selected_line = lines.len();
                lines.push(Line::styled(
                    format!("{key}{description}"),
                    palette.selected,
                ));
            } else {
                lines.push(Line::from(vec![
                    Span::styled(key, palette.accent),
                    Span::raw(*description),
                ]));
            }
            command_index += 1;
        }
    }

    lines.push(Line::default());
    lines.push(Line::styled("Keys", palette.tool));
    for (key, description) in [
        (
            "Enter / Alt+Enter",
            "Submit / insert a newline in the composer",
        ),
        (
            "Tab / Ctrl+↑↓",
            "Complete a slash command / browse input history",
        ),
        ("F1 / Ctrl+L / Ctrl+T", "Open help / logs / changes"),
        (
            "↑↓ / wheel / PgUp / PgDn",
            "Navigate help commands or scroll output",
        ),
        ("Esc / Ctrl+D", "Go back or cancel / quit"),
    ] {
        lines.push(Line::from(vec![
            Span::styled(format!("  {key:<26}  "), palette.accent),
            Span::raw(description),
        ]));
    }
    (lines, selected_line)
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use tokio::sync::mpsc;

    use super::*;
    use crate::commands::Command;
    use crate::display::Update;
    use crate::input::Editor;
    use crate::tui::RequestInput;

    #[test]
    fn help_selection_stays_visible_and_inserts_an_editable_command() {
        let workspace = std::env::temp_dir();
        let history = workspace.join(format!("sisu-help-test-{}", std::process::id()));
        let (requests, mut pending) = mpsc::channel(1);
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);

        for (width, no_color) in [(100, false), (30, true)] {
            let editor = Editor::new(history.clone(), workspace.clone()).unwrap();
            let mut ui = Ui::new(&workspace, 4096, no_color, editor);
            ui.ready = true;
            ui.key(key(KeyCode::F(1)), &requests).unwrap();
            ui.key(key(KeyCode::End), &requests).unwrap();
            ui.key(key(KeyCode::Up), &requests).unwrap();

            let mut terminal = Terminal::new(TestBackend::new(width, 10)).unwrap();
            terminal.draw(|frame| ui.draw(frame)).unwrap();
            let palette = Palette::new(no_color);
            let buffer = terminal.backend().buffer();
            let row = (0..10)
                .find(|&row| {
                    (0..width)
                        .map(|column| buffer[(column, row)].symbol())
                        .collect::<String>()
                        .contains("/cancel")
                })
                .expect("the selected command should scroll into view");
            let right_edge = &buffer[(width - if width >= 48 { 3 } else { 2 }, row)];
            assert_eq!(right_edge.bg, palette.selected.bg.unwrap_or(Color::Reset));
            assert_eq!(right_edge.modifier, palette.selected.add_modifier);

            ui.key(key(KeyCode::Home), &requests).unwrap();
            ui.key(key(KeyCode::Down), &requests).unwrap();
            ui.key(key(KeyCode::Down), &requests).unwrap();
            ui.key(key(KeyCode::Enter), &requests).unwrap();
            assert!(ui.view == Screen::Conversation);
            ui.key(
                KeyEvent::new_with_kind(KeyCode::Enter, KeyModifiers::NONE, KeyEventKind::Repeat),
                &requests,
            )
            .unwrap();
            assert!(pending.try_recv().is_err());

            for ch in "plan.json".chars() {
                ui.key(key(KeyCode::Char(ch)), &requests).unwrap();
            }
            ui.key(key(KeyCode::Enter), &requests).unwrap();
            let request = pending.try_recv().unwrap();
            assert!(
                matches!(request.input, RequestInput::Command(Command::Plan { goal }) if goal == ["load", "plan.json"])
            );

            ui.update(Update::Ready {
                model: "test-model".into(),
                mode: Mode::Chat,
                completions: Vec::new(),
                phase: Phase::Idle,
            });
            ui.editor.prefill("/help /status");
            ui.key(key(KeyCode::Enter), &requests).unwrap();
            assert!(ui.view == Screen::Help);
            ui.key(key(KeyCode::Enter), &requests).unwrap();
            assert!(ui.view == Screen::Conversation);
            assert!(pending.try_recv().is_err());
            ui.key(key(KeyCode::Enter), &requests).unwrap();
            assert!(matches!(
                pending.try_recv().unwrap().input,
                RequestInput::Command(Command::Status)
            ));
        }
        std::fs::remove_file(history).unwrap();
    }

    #[test]
    fn activity_uses_the_slate_palette_and_respects_no_color() {
        let mut transcript = Transcript::default();
        transcript.add(EntryKind::Progress, "Checking the workspace");
        transcript.add(EntryKind::File, "src/lib.rs");
        transcript.add(EntryKind::Success, "Check passed");

        for no_color in [false, true] {
            let palette = Palette::new(no_color);
            let mut terminal = Terminal::new(TestBackend::new(40, 4)).unwrap();
            terminal
                .draw(|frame| {
                    let area = frame.area();
                    frame.render_widget(Block::default().style(palette.canvas), area);
                    frame.render_widget(
                        Paragraph::new(transcript_lines(&transcript, palette)),
                        area,
                    );
                })
                .unwrap();

            let buffer = terminal.backend().buffer();
            for (row, glyph, style) in [
                (0, "T", palette.tool),
                (1, "F", palette.file),
                (2, "✓", palette.success),
            ] {
                let cell = &buffer[(1, row)];
                assert_eq!(cell.symbol(), glyph);
                assert_eq!(cell.fg, style.fg.unwrap_or(Color::Reset));
                assert_eq!(cell.bg, palette.canvas.bg.unwrap_or(Color::Reset));
            }
        }
    }
}
