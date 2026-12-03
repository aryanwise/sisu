use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tokio::time::timeout;

use super::RunnerError;
use super::deps::{DependencyInstallResult, DependencyInstaller};
use super::diagnostics::{Diagnostic, MissingPackage, PackageEcosystem, parse_diagnostics};
use super::git::{CheckpointOutcome, GitCheckpoint, create_checkpoint, restore_checkpoint};

/// Full output and parsed diagnostics from running a check/test command.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckResult {
    pub command: String,
    pub success: bool,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub diagnostics: Vec<Diagnostic>,
    pub missing_packages: Vec<MissingPackage>,
    pub duration_ms: u128,
}

/// Executes check/test commands, Git checkpoints, and allowlisted dependency installs.
#[derive(Debug, Clone)]
pub struct CommandRunner {
    pub timeout: Duration,
    pub extra_env: HashMap<String, String>,
    pub installer: DependencyInstaller,
}

impl Default for CommandRunner {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(120),
            extra_env: HashMap::new(),
            installer: DependencyInstaller::new(),
        }
    }
}

impl CommandRunner {
    pub fn new(timeout_secs: u64) -> Self {
        Self {
            timeout: Duration::from_secs(timeout_secs.max(1)),
            ..Self::default()
        }
    }

    /// Runs a check/test command (e.g. `"cargo check"`, `"pytest"`, `"tsc --noEmit"`) in `workspace`
    /// without invoking a shell, then parses stdout/stderr into structured diagnostics.
    pub async fn run_check(
        &self,
        workspace: &Path,
        command_str: &str,
    ) -> Result<CheckResult, RunnerError> {
        let tokens = tokenize_command(command_str)?;
        if tokens.is_empty() {
            return Err(RunnerError::InvalidCommand(
                "check command cannot be empty".into(),
            ));
        }

        let program = resolve_program(workspace, &tokens[0]);
        let args = &tokens[1..];

        let start = Instant::now();
        let mut cmd = Command::new(&program);
        cmd.args(args).current_dir(workspace);
        if let Some(path_env) = augmented_path() {
            cmd.env("PATH", path_env);
        }

        // Timestamp-based Python caches can retain the previous implementation after
        // two same-size edits in one second. Give each check a fresh cache namespace.
        let python_check = is_python_program(&tokens[0]);
        let bytecode_cache =
            python_check
                .then(tempfile::tempdir)
                .transpose()
                .map_err(|source| RunnerError::SpawnFailed {
                    command: command_str.to_owned(),
                    source,
                })?;
        if let Some(cache) = &bytecode_cache {
            cmd.env("PYTHONPYCACHEPREFIX", cache.path());
            cmd.env("PYTHONDONTWRITEBYTECODE", "1");
        }

        // If workspace has a local .venv site-packages and user runs python/pytest, surface it cleanly.
        if python_check && let Some(site_packages) = find_venv_site_packages(workspace) {
            let existing = std::env::var("PYTHONPATH").unwrap_or_default();
            let joined = if existing.is_empty() {
                site_packages.display().to_string()
            } else {
                format!("{}:{existing}", site_packages.display())
            };
            cmd.env("PYTHONPATH", joined);
        }

        for (k, v) in &self.extra_env {
            cmd.env(k, v);
        }

        let output = command_output(cmd, command_str, self.timeout).await?;

        let duration_ms = start.elapsed().as_millis();
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        let success = output.status.success();

        let (diagnostics, missing_packages) = if success {
            (Vec::new(), Vec::new())
        } else {
            parse_diagnostics(command_str, &stdout, &stderr, workspace)
        };

        Ok(CheckResult {
            command: command_str.to_string(),
            success,
            exit_code: output.status.code(),
            stdout,
            stderr,
            diagnostics,
            missing_packages,
            duration_ms,
        })
    }

    /// Creates a non-destructive Git checkpoint before editing workspace files.
    pub fn checkpoint(
        &self,
        workspace: &Path,
        label: &str,
    ) -> Result<CheckpointOutcome, RunnerError> {
        create_checkpoint(workspace, label)
    }

    /// Restores workspace files to a previously created Git checkpoint.
    pub fn restore(&self, workspace: &Path, checkpoint: &GitCheckpoint) -> Result<(), RunnerError> {
        restore_checkpoint(workspace, checkpoint)
    }

    /// Installs a single missing package using the allowlisted installer (`cargo add`, `uv add`, `npm install`).
    pub async fn install_dependency(
        &self,
        workspace: &Path,
        ecosystem: PackageEcosystem,
        package_name: &str,
    ) -> Result<DependencyInstallResult, RunnerError> {
        self.installer
            .install(workspace, ecosystem, package_name, self.timeout)
            .await
    }
}

/// Collects output from a non-interactive workspace command. On Unix both a timeout and dropping
/// the future stop the command's process group. On other platforms Tokio stops the direct child.
pub(super) async fn command_output(
    mut command: Command,
    display: &str,
    deadline: Duration,
) -> Result<Output, RunnerError> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);

    let spawn_error = |source| RunnerError::SpawnFailed {
        command: display.to_owned(),
        source,
    };
    let child = command.spawn().map_err(spawn_error)?;
    #[cfg(unix)]
    let mut group = ProcessGroup(child.id().and_then(|id| libc::pid_t::try_from(id).ok()));

    let output = timeout(deadline, child.wait_with_output()).await;
    #[cfg(unix)]
    if matches!(&output, Ok(Ok(_))) {
        group.0 = None;
    }
    output
        .map_err(|_| RunnerError::Timeout {
            command: display.to_owned(),
            timeout_secs: deadline.as_secs(),
        })?
        .map_err(spawn_error)
}

#[cfg(unix)]
struct ProcessGroup(Option<libc::pid_t>);

#[cfg(unix)]
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if let Some(id) = self.0 {
            // `process_group(0)` made the spawned PID the group ID. Cancelling the
            // whole group also stops commands spawned by a package manager or shell.
            unsafe { libc::killpg(id, libc::SIGKILL) };
        }
    }
}

/// Resolves a binary name, preferring project-local `.venv/bin/<prog>` and
/// `node_modules/.bin/<prog>` before falling back to `$PATH` and `~/.cargo/bin`.
pub(super) fn resolve_program(workspace: &Path, program: &str) -> PathBuf {
    let as_path = Path::new(program);
    if as_path.is_absolute() || program.contains('/') {
        return as_path.to_path_buf();
    }

    let local_candidates = [
        workspace.join(".venv/bin").join(program),
        workspace
            .join(".venv/Scripts")
            .join(format!("{program}.exe")),
        workspace.join("venv/bin").join(program),
        workspace.join("node_modules/.bin").join(program),
    ];
    for candidate in local_candidates {
        if candidate.is_file() {
            return candidate;
        }
    }

    if matches!(program, "python" | "python3") {
        for path in [".venv/bin/python", ".venv/Scripts/python.exe"] {
            let candidate = workspace.join(path);
            if candidate.is_file() {
                return candidate;
            }
        }
    }

    if matches!(program, "cargo" | "rustc")
        && let Ok(home) = std::env::var("HOME")
    {
        let cargo_bin = PathBuf::from(home).join(".cargo/bin").join(program);
        if cargo_bin.is_file() {
            return cargo_bin;
        }
    }

    PathBuf::from(program)
}

/// Ensures standard local toolchain directories (`~/.cargo/bin`, `/opt/homebrew/bin`,
/// `/usr/local/bin`) are present on `PATH` when invoked from minimal non-login environments.
pub(super) fn augmented_path() -> Option<std::ffi::OsString> {
    let existing = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs: Vec<PathBuf> = std::env::split_paths(&existing).collect();
    let mut candidates = Vec::new();
    if let Ok(home) = std::env::var("HOME") {
        candidates.push(PathBuf::from(home).join(".cargo/bin"));
    }
    candidates.push(PathBuf::from("/opt/homebrew/bin"));
    candidates.push(PathBuf::from("/usr/local/bin"));

    for dir in candidates {
        if dir.is_dir() && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    std::env::join_paths(dirs).ok()
}

fn is_python_program(program: &str) -> bool {
    let base = Path::new(program)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(program);
    base.starts_with("python") || base == "pytest"
}

fn find_venv_site_packages(workspace: &Path) -> Option<PathBuf> {
    for venv in [".venv", "venv"] {
        let lib_dir = workspace.join(venv).join("lib");
        if let Ok(entries) = std::fs::read_dir(&lib_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with("python") {
                    let sp = entry.path().join("site-packages");
                    if sp.is_dir() {
                        return Some(sp);
                    }
                }
            }
        }
    }
    None
}

/// Tokenizes a command string into argv tokens without invoking a shell or expanding variables.
pub fn tokenize_command(input: &str) -> Result<Vec<String>, RunnerError> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut started = false;

    for ch in input.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            started = true;
        } else if ch == '\\' && quote != Some('\'') {
            escaped = true;
            started = true;
        } else if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                current.push(ch);
            }
        } else if ch == '\'' || ch == '"' {
            quote = Some(ch);
            started = true;
        } else if ch.is_whitespace() {
            if started {
                tokens.push(std::mem::take(&mut current));
                started = false;
            }
        } else {
            current.push(ch);
            started = true;
        }
    }

    if quote.is_some() || escaped {
        return Err(RunnerError::InvalidCommand(
            "unterminated quote or escape in command".into(),
        ));
    }
    if started {
        tokens.push(current);
    }
    Ok(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn delayed_child() -> tempfile::TempDir {
        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(
            workspace.path().join("check.sh"),
            "(sleep 1; touch survived) &\ntouch started\nwait\n",
        )
        .unwrap();
        workspace
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelling_a_check_stops_its_descendants() {
        let workspace = delayed_child();
        let path = workspace.path().to_path_buf();
        let check = tokio::spawn(async move {
            CommandRunner::default()
                .run_check(&path, "/bin/sh ./check.sh")
                .await
        });
        timeout(Duration::from_secs(3), async {
            while !workspace.path().join("started").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        check.abort();
        assert!(check.await.unwrap_err().is_cancelled());
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert!(!workspace.path().join("survived").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timing_out_a_check_stops_its_descendants() {
        let workspace = delayed_child();
        let runner = CommandRunner {
            timeout: Duration::from_millis(500),
            ..CommandRunner::default()
        };
        assert!(matches!(
            runner
                .run_check(workspace.path(), "/bin/sh ./check.sh")
                .await,
            Err(RunnerError::Timeout { .. })
        ));
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert!(workspace.path().join("started").exists());
        assert!(!workspace.path().join("survived").exists());
    }

    #[test]
    fn tokenizes_commands_safely() {
        assert_eq!(
            tokenize_command("cargo check --message-format=short").unwrap(),
            vec!["cargo", "check", "--message-format=short"]
        );
        assert_eq!(
            tokenize_command("pytest -k 'my test'").unwrap(),
            vec!["pytest", "-k", "my test"]
        );
        assert!(tokenize_command("pytest 'unclosed").is_err());
    }
}
