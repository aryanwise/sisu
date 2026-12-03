mod app;
mod commands;
mod config;
mod display;
mod input;
mod llm;
mod session;
mod tui;

use clap::{CommandFactory, FromArgMatches};
use commands::{Args, Command};
use display::{Display, Event};
use std::io::{self, IsTerminal, Read};
use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    let options: Vec<_> = std::env::args_os().take_while(|arg| arg != "--").collect();
    let json_requested = options.iter().any(|arg| arg == "--json");
    let no_color =
        options.iter().any(|arg| arg == "--no-color") || std::env::var_os("NO_COLOR").is_some();
    let mut command = Args::command();
    if no_color || json_requested {
        command = command.color(clap::ColorChoice::Never);
    }
    let matches = match command.try_get_matches() {
        Ok(matches) => matches,
        Err(error) if json_requested && error.use_stderr() => {
            let _ = Display::new(true, false).render(&Event::Failed {
                message: error.to_string(),
            });
            return ExitCode::from(2);
        }
        Err(error) => error.exit(),
    };
    let args = Args::from_arg_matches(&matches).unwrap_or_else(|error| error.exit());
    let mut display = Display::new(args.json, args.quiet);
    match run(args, &mut display).await {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            let _ = display.render(&Event::Failed { message: error });
            ExitCode::FAILURE
        }
    }
}

async fn run(mut args: Args, display: &mut Display) -> Result<u8, String> {
    if let Some(Command::Create { path, template }) = &args.command {
        let report = app::create_project(&args.workspace.join(path), template)?;
        display.render(&Event::Output {
            kind: "create".into(),
            data: serde_json::json!(report),
        })?;
        return Ok(0);
    }
    if let Some(Command::Open { path }) = &args.command {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Err("`sisu open` needs an interactive terminal.".into());
        }
        args.workspace = app::project_path(&args.workspace, path)?;
        args.command = None;
    }
    let workspace = app::open_workspace(&args.workspace)?;
    let overrides = config::Overrides {
        model: args.model,
        endpoint: args.endpoint,
        timeout_secs: args.timeout_secs,
        context_limit: args.context_limit,
    };
    let config = config::Config::load(&workspace, &overrides)?;
    if args.command.is_none() && io::stdin().is_terminal() {
        if args.json {
            return Err(
                "Interactive --json is unsupported. Use a subcommand or pipe a prompt.".into(),
            );
        }
        if !io::stdout().is_terminal() {
            return Err(
                "The terminal UI needs terminal output. Use a subcommand or pipe a prompt.".into(),
            );
        }
        let context_limit = config.context_limit;
        let (request_tx, request_rx) = tokio::sync::mpsc::channel(1);
        let (update_tx, update_rx) = tokio::sync::mpsc::unbounded_channel();
        let editor = input::Editor::new(app::App::history_path(&workspace)?, workspace.clone())?;
        let no_color = args.no_color || std::env::var_os("NO_COLOR").is_some();
        let worker_workspace = workspace.clone();
        // Move dispatch to a separate Tokio task so filesystem work in core
        // cannot hold up reads or draws on the terminal.
        let worker = tokio::spawn(async move {
            let mut display = Display::for_tui(args.quiet, update_tx);
            let mut app = app::App::new(worker_workspace, config, overrides, &mut display);
            if let Some(id) = args.session {
                app.restore_session(&id)?;
            }
            app.run_interactive(request_rx).await
        });
        let interface = tui::run(
            &workspace,
            context_limit,
            no_color,
            editor,
            request_tx,
            update_rx,
        )
        .await;
        let result = worker
            .await
            .map_err(|e| format!("Command worker failed: {e}"))?;
        result?;
        interface?;
        return Ok(0);
    }
    let mut app = app::App::new(workspace, config, overrides, display);
    if let Some(id) = args.session {
        app.restore_session(&id)?;
    }
    let command = args.command.unwrap_or_else(|| Command::Chat {
        prompt: vec!["-".into()],
    });
    let command = resolve_stdin(command)?;
    if let Err(error) = app.dispatch(command, None).await {
        app.record_failure(&error)?;
        return Ok(1);
    }
    Ok(app.exit_code)
}

fn resolve_stdin(command: Command) -> Result<Command, String> {
    match command {
        Command::Chat { prompt } if prompt.is_empty() || prompt == ["-"] => {
            if io::stdin().is_terminal() {
                return Err("Provide a prompt or pipe text into `sisu chat -`.".into());
            }
            let prompt = read_prompt(io::stdin().lock())?;
            Ok(Command::Chat {
                prompt: vec![prompt],
            })
        }
        Command::Plan { goal } if goal == ["-"] => {
            if io::stdin().is_terminal() {
                return Err("Pipe a goal into `sisu plan -`.".into());
            }
            let goal = read_prompt(io::stdin().lock())?;
            Ok(Command::Plan { goal: vec![goal] })
        }
        Command::Build {
            goal,
            command,
            use_plan,
            language,
        } if goal == ["-"] => {
            if io::stdin().is_terminal() {
                return Err("Pipe a goal into `sisu build -`.".into());
            }
            let goal = read_prompt(io::stdin().lock())?;
            Ok(Command::Build {
                goal: vec![goal],
                command,
                use_plan,
                language,
            })
        }
        Command::Repair {
            goal,
            command,
            max_attempts,
        } if goal == ["-"] => {
            if io::stdin().is_terminal() {
                return Err("Pipe a goal into `sisu repair -`.".into());
            }
            let goal = read_prompt(io::stdin().lock())?;
            Ok(Command::Repair {
                goal: vec![goal],
                command,
                max_attempts,
            })
        }
        other => Ok(other),
    }
}

fn read_prompt(input: impl Read) -> Result<String, String> {
    const MAX: u64 = 1024 * 1024;
    let mut bytes = Vec::new();
    input
        .take(MAX + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Cannot read stdin: {e}"))?;
    if bytes.len() as u64 > MAX {
        return Err("Piped input exceeds 1 MiB. Provide a smaller prompt.".into());
    }
    String::from_utf8(bytes).map_err(|_| "Piped input must be UTF-8 text.".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stdin_is_bounded_and_literal() {
        assert_eq!(
            read_prompt(&b"code:\n    return 42\n"[..]).unwrap(),
            "code:\n    return 42\n"
        );
        assert!(
            read_prompt(std::io::repeat(b'x'))
                .unwrap_err()
                .contains("1 MiB")
        );
        assert!(read_prompt(&[0xff][..]).unwrap_err().contains("UTF-8"));
    }
}
