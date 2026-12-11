use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::sisu_execution::ast::{
    InspectedSymbol, check_syntax, find_symbol_match, inspect_file_symbols,
};
use crate::sisu_execution::plan::PlannedMilestone;
use crate::sisu_execution::{ExecutionEvent, RunProgress};
use crate::sisu_search::SisuSearchEngine;
use crate::sisu_specs::language_config::LanguageConfig;
use crate::sisu_specs::shadow_git::ShadowGit;
use crate::sisu_specs::workspace_state::{WorkspaceSpec, WorkspaceState, save_workspace_state};

/// Output from a single verification command executed inside the isolated
/// language environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandCheckResult {
    pub command: String,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub passed: bool,
}

/// Verified symbol location confirmed on disk by Tree-sitter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedSymbol {
    pub file: String,
    pub symbol: String,
    pub line: usize,
    pub kind: String,
}

/// Concrete reason why the deterministic milestone lock blocked progression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MilestoneGateFailure {
    EmptyDiff {
        base_commit: String,
    },
    MissingTargetFile {
        file: String,
    },
    SyntaxError {
        file: String,
        line: usize,
        message: String,
    },
    MissingOrStubSymbol {
        symbol: String,
        target_files: Vec<String>,
        reason: String,
    },
    CommandFailed {
        command: String,
        exit_code: i32,
        stdout: String,
        stderr: String,
    },
}

impl std::fmt::Display for MilestoneGateFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyDiff { base_commit } => write!(
                f,
                "no workspace changes detected in shadow.git relative to checkpoint '{base_commit}'"
            ),
            Self::MissingTargetFile { file } => {
                write!(f, "expected target file '{file}' does not exist on disk")
            }
            Self::SyntaxError {
                file,
                line,
                message,
            } => write!(f, "syntax error in {file}:{line}: {message}"),
            Self::MissingOrStubSymbol {
                symbol,
                target_files,
                reason,
            } => write!(
                f,
                "symbol '{symbol}' failed AST verification in [{}]: {reason}",
                target_files.join(", ")
            ),
            Self::CommandFailed {
                command,
                exit_code,
                stderr,
                ..
            } => write!(
                f,
                "verify command '{command}' failed (exit {exit_code}): {}",
                stderr.lines().next().unwrap_or("(no stderr)")
            ),
        }
    }
}

/// Complete verification result for a milestone attempt.
#[derive(Debug, Clone)]
pub struct CheckReport {
    pub milestone_id: String,
    pub passed: bool,
    pub changed_files: Vec<String>,
    pub verified_symbols: Vec<VerifiedSymbol>,
    pub command_results: Vec<CommandCheckResult>,
    pub failures: Vec<MilestoneGateFailure>,
    pub combined_stderr: String,
    pub combined_stdout: String,
    /// Set ONLY when all 3 milestone gates pass and `ShadowGit::snapshot` succeeds.
    pub snapshot_commit: Option<String>,
}

/// Deterministic anti-hallucination & anti-cheating milestone checker.
///
/// Milestone `n` CANNOT advance to `n + 1` unless ALL 3 gates succeed:
/// 1. `.sisu/shadow.git` shows a non-empty diff against `base_checkpoint`.
/// 2. Tree-sitter AST confirms every `expected_symbol` exists in `target_files`
///    with valid syntax and a non-stub body (`pass`, `...`, `todo!()`, `unimplemented!()`,
///    empty `{}` bodies, and `NotImplementedError` stubs are rejected).
/// 3. Every command in `WorkspaceSpec::effective_verify_cmds()` exits `0` inside
///    the isolated language environment (`LanguageConfig::build_command`).
#[derive(Debug, Default, Clone)]
pub struct MilestoneChecker;

impl MilestoneChecker {
    pub fn new() -> Self {
        Self
    }

    #[allow(clippy::too_many_arguments)]
    pub fn verify_milestone(
        &self,
        project_dir: &Path,
        workspace_spec: &WorkspaceSpec,
        language: &LanguageConfig,
        milestone: &PlannedMilestone,
        base_checkpoint: &str,
        shadow_git: &ShadowGit,
        search: &SisuSearchEngine,
        telemetry_log_ids: &[i64],
        state: &mut WorkspaceState,
        commit_snapshot_on_pass: bool,
    ) -> Result<CheckReport> {
        self.verify_milestone_observed(
            project_dir,
            workspace_spec,
            language,
            milestone,
            base_checkpoint,
            shadow_git,
            search,
            telemetry_log_ids,
            state,
            commit_snapshot_on_pass,
            RunProgress::default(),
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn verify_milestone_observed(
        &self,
        project_dir: &Path,
        workspace_spec: &WorkspaceSpec,
        language: &LanguageConfig,
        milestone: &PlannedMilestone,
        base_checkpoint: &str,
        shadow_git: &ShadowGit,
        search: &SisuSearchEngine,
        telemetry_log_ids: &[i64],
        state: &mut WorkspaceState,
        commit_snapshot_on_pass: bool,
        progress: RunProgress<'_>,
        attempt: Option<u32>,
    ) -> Result<CheckReport> {
        progress.check()?;
        let mut failures = Vec::new();

        // Gate 1: Non-empty diff against milestone n-1 checkpoint in `.sisu/shadow.git`.
        let diff = shadow_git.diff_summary_from(base_checkpoint)?;
        if !diff.has_changes {
            failures.push(MilestoneGateFailure::EmptyDiff {
                base_commit: base_checkpoint.to_owned(),
            });
        }

        // Gate 2: Tree-sitter syntax + expected_symbols non-stub verification on target_files.
        let mut all_symbols: Vec<(String, InspectedSymbol)> = Vec::new();
        for rel_file in &milestone.target_files {
            let full_path = project_dir.join(rel_file);
            if !full_path.is_file() {
                failures.push(MilestoneGateFailure::MissingTargetFile {
                    file: rel_file.clone(),
                });
                continue;
            }
            let content = std::fs::read_to_string(&full_path)
                .with_context(|| format!("failed to read target file {}", full_path.display()))?;

            let syntax = check_syntax(&full_path, &content);
            if syntax.has_error {
                for err in syntax.errors {
                    failures.push(MilestoneGateFailure::SyntaxError {
                        file: rel_file.clone(),
                        line: err.line,
                        message: format!(
                            "unexpected {} near '{}'",
                            if err.is_missing { "missing token" } else { "syntax" },
                            err.snippet
                        ),
                    });
                }
            }

            if let Ok(syms) = inspect_file_symbols(&full_path, &content) {
                for sym in syms {
                    all_symbols.push((rel_file.clone(), sym));
                }
            }
        }

        let mut verified_symbols = Vec::new();
        let flat_syms: Vec<InspectedSymbol> = all_symbols.iter().map(|(_, s)| s.clone()).collect();
        for expected in &milestone.expected_symbols {
            match find_symbol_match(&flat_syms, expected) {
                Some(matched) if !matched.is_stub => {
                    let file = all_symbols
                        .iter()
                        .find(|(_, s)| s == matched)
                        .map(|(f, _)| f.clone())
                        .unwrap_or_default();
                    verified_symbols.push(VerifiedSymbol {
                        file,
                        symbol: expected.clone(),
                        line: matched.line,
                        kind: matched.kind.clone(),
                    });
                }
                Some(stub) => {
                    failures.push(MilestoneGateFailure::MissingOrStubSymbol {
                        symbol: expected.clone(),
                        target_files: milestone.target_files.clone(),
                        reason: stub
                            .stub_reason
                            .clone()
                            .unwrap_or_else(|| "body is an empty stub".to_owned()),
                    });
                }
                None => {
                    failures.push(MilestoneGateFailure::MissingOrStubSymbol {
                        symbol: expected.clone(),
                        target_files: milestone.target_files.clone(),
                        reason: "symbol declaration not found in target_files".to_owned(),
                    });
                }
            }
        }

        // Gate 3: Execute every verification command inside the isolated environment.
        let mut command_results = Vec::new();
        let mut stderr_parts = Vec::new();
        let mut stdout_parts = Vec::new();

        for cmd_str in workspace_spec.effective_verify_cmds() {
            progress.check()?;
            let res = run_verify_command(project_dir, language, &cmd_str)?;
            progress.emit(|| ExecutionEvent::VerifierFinished {
                milestone_id: milestone.id.clone(),
                attempt,
                result: res.clone(),
            });
            if !res.stderr.trim().is_empty() {
                stderr_parts.push(res.stderr.clone());
            }
            if !res.stdout.trim().is_empty() {
                stdout_parts.push(res.stdout.clone());
            }
            if !res.passed {
                failures.push(MilestoneGateFailure::CommandFailed {
                    command: res.command.clone(),
                    exit_code: res.exit_code,
                    stdout: res.stdout.clone(),
                    stderr: res.stderr.clone(),
                });
            }
            command_results.push(res);
        }
        progress.check()?;

        // Append gate failure summaries into stderr when commands alone had empty stderr.
        for failure in &failures {
            if !matches!(failure, MilestoneGateFailure::CommandFailed { .. }) {
                stderr_parts.push(failure.to_string());
            }
        }

        let passed = failures.is_empty();

        // Update SQLite `rerank_logs.checker_passed` telemetry for all retrieval logs in this attempt.
        for &log_id in telemetry_log_ids {
            let _ = search.record_checker_outcome(log_id, passed)?;
        }

        let snapshot_commit = if passed && commit_snapshot_on_pass {
            let snap = shadow_git.snapshot(&format!(
                "sisu: milestone {} - {}",
                milestone.id, milestone.title
            ))?;
            let summary = format!(
                "{}: {} [verified {} symbols, {} files, snap {}]",
                milestone.id,
                milestone.title,
                verified_symbols.len(),
                diff.changed_files.len(),
                snap
            );
            state.complete_milestone(&milestone.id, summary)?;
            save_workspace_state(project_dir, state)?;
            Some(snap)
        } else {
            if !passed {
                let _ = state.fail_milestone(&milestone.id, None, false);
                let _ = save_workspace_state(project_dir, state);
            }
            None
        };

        Ok(CheckReport {
            milestone_id: milestone.id.clone(),
            passed,
            changed_files: diff.changed_files,
            verified_symbols,
            command_results,
            failures,
            combined_stderr: stderr_parts.join("\n"),
            combined_stdout: stdout_parts.join("\n"),
            snapshot_commit,
        })
    }
}

/// Run a single command string inside `project_dir` with the language's isolated
/// environment variables (`VIRTUAL_ENV`, `PATH`, `CARGO_TARGET_DIR`, etc.).
pub fn run_verify_command(
    project_dir: &Path,
    language: &LanguageConfig,
    command_line: &str,
) -> Result<CommandCheckResult> {
    let (program, args) = split_command_line(command_line)?;
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut cmd = language.build_command(project_dir, &program, &arg_refs);

    match cmd.output() {
        Ok(output) => {
            let exit_code = output.status.code().unwrap_or(-1);
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            Ok(CommandCheckResult {
                command: command_line.to_owned(),
                exit_code,
                stdout,
                stderr,
                passed: output.status.success(),
            })
        }
        Err(err) => Ok(CommandCheckResult {
            command: command_line.to_owned(),
            exit_code: 127,
            stdout: String::new(),
            stderr: format!("failed to spawn verify command '{program}': {err}"),
            passed: false,
        }),
    }
}

/// Minimal POSIX-style argument splitter supporting single and double quotes.
pub fn split_command_line(input: &str) -> Result<(String, Vec<String>)> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    for ch in input.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' if !in_single => escaped = true,
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            c if c.is_whitespace() && !in_single && !in_double => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }

    if in_single || in_double {
        bail!("unterminated quote in verification command: {input}");
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    if tokens.is_empty() {
        bail!("verification command cannot be empty");
    }

    let program = tokens.remove(0);
    Ok((program, tokens))
}
