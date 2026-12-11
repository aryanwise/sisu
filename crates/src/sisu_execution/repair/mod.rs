use std::collections::{BTreeSet, HashSet};
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::sisu_execution::ast::{
    EscalationLevel, RepairAstSlice, check_syntax, extract_repair_context,
};
use crate::sisu_execution::checker::{CheckReport, MilestoneChecker, MilestoneGateFailure};
use crate::sisu_execution::plan::PlannedMilestone;
use crate::sisu_execution::{
    ExecutionLlm, ExecutionPhase, FileEdit, apply_edits_safely,
    compute_patch_hash, is_path_locked, normalize_rel_path, parse_edit_batch_response,
};
use crate::sisu_search::{BuildSnippet, RepairHit, SearchFilter, SisuSearchEngine};
use crate::sisu_specs::language_config::LanguageConfig;
use crate::sisu_specs::prompts::{
    ModelPromptProfile, format_repair_error_anchors, repair_phase_guidance,
    repair_retry_strategy_guidance,
};
use crate::sisu_specs::shadow_git::ShadowGit;
use crate::sisu_specs::workspace_state::{
    RepairAttemptLog, WorkspaceSpec, WorkspaceState, save_workspace_state,
};

/// Structured diagnostic extracted from compiler, type-checker, or test `stderr`/output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructuredError {
    pub error_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    pub message: String,
    /// Specific diagnostic codes, phrases, and target field/symbol tokens
    /// preserved from multi-line tracebacks and compiler diagnostics.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub detail_tokens: Vec<String>,
}

/// Configuration for the bounded repair loop.
#[derive(Debug, Clone)]
pub struct RepairConfig {
    /// Maximum repair attempts before rolling back to the last clean checkpoint.
    pub max_retries: u32,
    /// Top-K `repair_lookup` hits fetched per attempt.
    pub repair_top_k: usize,
    /// Character budget for each progressive AST slice.
    pub max_slice_chars: usize,
    /// When `true` (default), repair edits are restricted to `milestone.target_files`.
    pub enforce_target_files: bool,
}

impl Default for RepairConfig {
    fn default() -> Self {
        Self {
            max_retries: 3,
            repair_top_k: 3,
            max_slice_chars: 4000,
            enforce_target_files: true,
        }
    }
}

/// Telemetry & detailed diagnostic trace record for a single repair retry attempt.
#[derive(Debug, Clone)]
pub struct RepairAttemptRecord {
    pub attempt: u32,
    pub escalation_level: EscalationLevel,
    pub parsed_errors: Vec<StructuredError>,
    pub ast_slice: Option<RepairAstSlice>,
    pub repair_query: String,
    pub repair_hits_count: usize,
    pub related_prereqs_count: usize,
    pub repair_log_ids: Vec<i64>,
    pub parse_ok: bool,
    pub parse_error: Option<String>,
    pub path_check_ok: bool,
    pub patch_hash: Option<String>,
    pub skipped_duplicate: bool,
    pub syntax_precheck_failed: bool,
    pub verifier_exit_codes: Vec<i32>,
    pub gate_failure_reasons: Vec<String>,
    pub checker_passed: bool,
}

impl RepairAttemptRecord {
    fn to_state_log(&self) -> RepairAttemptLog {
        RepairAttemptLog {
            attempt: self.attempt,
            escalation_level: self.escalation_level.to_string(),
            parse_ok: self.parse_ok,
            parse_error: self.parse_error.clone(),
            syntax_precheck_failed: self.syntax_precheck_failed,
            skipped_duplicate: self.skipped_duplicate,
            verifier_exit_codes: self.verifier_exit_codes.clone(),
            gate_failures: self.gate_failure_reasons.clone(),
            patch_hash: self.patch_hash.clone(),
            checker_passed: self.checker_passed,
        }
    }
}

/// Complete outcome of running [`RepairLoop::run`].
#[derive(Debug, Clone)]
pub struct RepairOutcome {
    pub recovered: bool,
    pub attempts: Vec<RepairAttemptRecord>,
    pub final_check: Option<CheckReport>,
    pub rolled_back_to: Option<String>,
}

/// Bounded repair loop with structured error parsing, Tree-sitter syntax
/// pre-checks, progressive 3-level AST scope escalation, `failed_hashes`
/// deduplication, and `ShadowGit::rollback` on retry exhaustion.
pub struct RepairLoop {
    config: RepairConfig,
}

impl RepairLoop {
    pub fn new(config: RepairConfig) -> Self {
        Self { config }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn run(
        &self,
        project_dir: &Path,
        workspace_spec: &WorkspaceSpec,
        language: &LanguageConfig,
        milestone: &PlannedMilestone,
        checkpoint_commit: &str,
        initial_failure: &CheckReport,
        search_filter: &SearchFilter,
        shadow_git: &ShadowGit,
        checker: &MilestoneChecker,
        search: &SisuSearchEngine,
        llm: &dyn ExecutionLlm,
        state: &mut WorkspaceState,
    ) -> Result<RepairOutcome> {
        self.run_observed(
            project_dir,
            workspace_spec,
            language,
            milestone,
            checkpoint_commit,
            initial_failure,
            search_filter,
            shadow_git,
            checker,
            search,
            llm,
            state,
            super::RunProgress::default(),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_observed(
        &self,
        project_dir: &Path,
        workspace_spec: &WorkspaceSpec,
        language: &LanguageConfig,
        milestone: &PlannedMilestone,
        checkpoint_commit: &str,
        initial_failure: &CheckReport,
        search_filter: &SearchFilter,
        shadow_git: &ShadowGit,
        checker: &MilestoneChecker,
        search: &SisuSearchEngine,
        llm: &dyn ExecutionLlm,
        state: &mut WorkspaceState,
        progress: super::RunProgress<'_>,
    ) -> Result<RepairOutcome> {
        let mut attempts = Vec::new();
        let mut last_verifier_stderr = initial_failure.combined_stderr.clone();
        let mut last_verifier_stdout = initial_failure.combined_stdout.clone();
        let mut last_verifier_failures = initial_failure.failures.clone();
        let mut transient_feedback: Option<String> = None;
        let mut last_patch_hash: Option<String> = None;
        let mut prev_error_signature: Option<String> = None;

        for attempt in 1..=self.config.max_retries {
            progress.check()?;
            progress.emit(|| super::ExecutionEvent::RepairStarted {
                milestone_id: milestone.id.clone(),
                attempt,
                max_attempts: self.config.max_retries,
            });
            let level = EscalationLevel::for_attempt(attempt);

            // 1. Parse stderr + checker gate failures into structured diagnostics,
            // preferring the deepest editable workspace frame over external/locked frames.
            let default_file = milestone.target_files.first().map(String::as_str);
            let parsed_errors = parse_diagnostics_in_workspace(
                Some(project_dir),
                &workspace_spec.locked_paths,
                &last_verifier_stderr,
                &last_verifier_stdout,
                &last_verifier_failures,
                default_file,
            );
            let current_error_sig =
                compute_error_signature(&parsed_errors, &last_verifier_failures);
            let repeated_same_error = attempt > 1
                && prev_error_signature.as_deref() == Some(current_error_sig.as_str());
            prev_error_signature = Some(current_error_sig);
            let primary_err = parsed_errors.first();

            // 2. Always load FULL current on-disk target files so whole-file replacements
            // never lose declarations outside the suspect AST focus region.
            let full_targets = read_full_target_files(project_dir, &milestone.target_files);

            // 3. Progressive AST scope escalation highlights the suspect region & expands symbols.
            let focus_file = primary_err.and_then(|e| e.file.as_deref()).or(default_file);
            let focus_line = primary_err.and_then(|e| e.line).unwrap_or(1);

            let ast_slice = focus_file.and_then(|rel| {
                let full = project_dir.join(rel);
                let src = std::fs::read_to_string(&full).ok()?;
                Some(extract_repair_context(
                    &full,
                    &src,
                    focus_line,
                    level,
                    self.config.max_slice_chars,
                ))
            });

            // 4. Build clean progressively widened Repair query (stripping internal engine enums).
            let repair_query = build_repair_query(&parsed_errors, ast_slice.as_ref(), level);
            let repair_res =
                search.repair_lookup(&repair_query, search_filter, self.config.repair_top_k)?;
            let mut repair_log_ids = vec![repair_res.log_id];

            // Level 3 (ParentContainer): expand shard context via `related_ids` prerequisites.
            let mut expanded_prereqs: Vec<BuildSnippet> = Vec::new();
            if level == EscalationLevel::ParentContainer {
                let mut seen_rel = BTreeSet::new();
                for hit in &repair_res.hits {
                    for rel_id in &hit.related_ids {
                        if expanded_prereqs.len() >= 2 {
                            break;
                        }
                        if seen_rel.insert(rel_id.clone()) {
                            if let Some(fetched) = search.build_fetch(rel_id)? {
                                repair_log_ids.push(fetched.log_id);
                                expanded_prereqs.push(fetched.snippet);
                            }
                        }
                    }
                }
            }
            progress.retrieval(Some(&milestone.id), Some(attempt), &repair_log_ids);
            progress.check()?;

            let prompt_stderr = match transient_feedback.as_deref() {
                Some(note) if !last_verifier_stderr.trim().is_empty() => {
                    format!("{note}\n\nPrevious verifier diagnostics:\n{last_verifier_stderr}")
                }
                Some(note) => note.to_owned(),
                None => last_verifier_stderr.clone(),
            };

            // 5. Prompt LLM with shared prompts guidance, anti-repeat/strategy-shift context,
            //    original goal, FULL target files, highlighted AST focus region, structured
            //    error, and repair shard hits.
            let prompt = build_repair_prompt_with_history(
                workspace_spec,
                milestone,
                attempt,
                self.config.max_retries,
                level,
                &parsed_errors,
                &prompt_stderr,
                &full_targets,
                ast_slice.as_ref(),
                &repair_res.hits,
                &expanded_prereqs,
                &state.failed_hashes,
                &attempts,
                repeated_same_error,
            );
            let raw_response = progress
                .complete(llm, &prompt, ExecutionPhase::Repair)
                .await
                .with_context(|| {
                    format!(
                        "LLM failed during repair attempt {attempt} for milestone '{}'",
                        milestone.id
                    )
                })?;

            let edits = match parse_edit_batch_response(&raw_response) {
                Ok(edits) if !edits.is_empty() => edits,
                Ok(_) => {
                    for &id in &repair_log_ids {
                        let _ = search.record_checker_outcome(id, false);
                    }
                    let parse_err = "repair LLM returned zero edits".to_owned();
                    let rec = RepairAttemptRecord {
                        attempt,
                        escalation_level: level,
                        parsed_errors,
                        ast_slice,
                        repair_query,
                        repair_hits_count: repair_res.hits.len(),
                        related_prereqs_count: expanded_prereqs.len(),
                        repair_log_ids,
                        parse_ok: false,
                        parse_error: Some(parse_err.clone()),
                        path_check_ok: false,
                        patch_hash: None,
                        skipped_duplicate: false,
                        syntax_precheck_failed: false,
                        verifier_exit_codes: Vec::new(),
                        gate_failure_reasons: vec![parse_err.clone()],
                        checker_passed: false,
                    };
                    state.record_repair_diagnostic(&milestone.id, rec.to_state_log());
                    let _ = save_workspace_state(project_dir, state);
                    progress.repair_finished(&milestone.id, &rec);
                    attempts.push(rec);
                    transient_feedback = Some(parse_err);
                    continue;
                }
                Err(err) => {
                    for &id in &repair_log_ids {
                        let _ = search.record_checker_outcome(id, false);
                    }
                    let parse_err = format!("failed to parse repair edits: {err}");
                    let rec = RepairAttemptRecord {
                        attempt,
                        escalation_level: level,
                        parsed_errors,
                        ast_slice,
                        repair_query,
                        repair_hits_count: repair_res.hits.len(),
                        related_prereqs_count: expanded_prereqs.len(),
                        repair_log_ids,
                        parse_ok: false,
                        parse_error: Some(parse_err.clone()),
                        path_check_ok: false,
                        patch_hash: None,
                        skipped_duplicate: false,
                        syntax_precheck_failed: false,
                        verifier_exit_codes: Vec::new(),
                        gate_failure_reasons: vec![parse_err.clone()],
                        checker_passed: false,
                    };
                    state.record_repair_diagnostic(&milestone.id, rec.to_state_log());
                    let _ = save_workspace_state(project_dir, state);
                    progress.repair_finished(&milestone.id, &rec);
                    attempts.push(rec);
                    transient_feedback = Some(parse_err);
                    continue;
                }
            };

            // 6. Deduplicate against `WorkspaceState::failed_hashes`.
            let patch_hash = compute_patch_hash(&edits);
            last_patch_hash = Some(patch_hash.clone());
            if state.failed_hashes.iter().any(|h| h == &patch_hash) {
                for &id in &repair_log_ids {
                    let _ = search.record_checker_outcome(id, false);
                }
                let reason = format!(
                    "Duplicate patch hash {patch_hash} was already tried and failed; generate a distinct fix."
                );
                let rec = RepairAttemptRecord {
                    attempt,
                    escalation_level: level,
                    parsed_errors,
                    ast_slice,
                    repair_query,
                    repair_hits_count: repair_res.hits.len(),
                    related_prereqs_count: expanded_prereqs.len(),
                    repair_log_ids,
                    parse_ok: true,
                    parse_error: None,
                    path_check_ok: true,
                    patch_hash: Some(patch_hash),
                    skipped_duplicate: true,
                    syntax_precheck_failed: false,
                    verifier_exit_codes: Vec::new(),
                    gate_failure_reasons: vec![reason.clone()],
                    checker_passed: false,
                };
                state.record_repair_diagnostic(&milestone.id, rec.to_state_log());
                let _ = save_workspace_state(project_dir, state);
                progress.repair_finished(&milestone.id, &rec);
                attempts.push(rec);
                transient_feedback = Some(reason);
                continue;
            }

            // 7. Tree-sitter syntax pre-check BEFORE writing or running full `verify_cmds`.
            let syntax_failures = precheck_edits_syntax(&edits);
            if !syntax_failures.is_empty() {
                state.record_failed_hash(patch_hash.clone());
                for &id in &repair_log_ids {
                    let _ = search.record_checker_outcome(id, false);
                }
                let reasons: Vec<String> = syntax_failures.iter().map(ToString::to_string).collect();
                let rec = RepairAttemptRecord {
                    attempt,
                    escalation_level: level,
                    parsed_errors,
                    ast_slice,
                    repair_query,
                    repair_hits_count: repair_res.hits.len(),
                    related_prereqs_count: expanded_prereqs.len(),
                    repair_log_ids,
                    parse_ok: true,
                    parse_error: None,
                    path_check_ok: true,
                    patch_hash: Some(patch_hash),
                    skipped_duplicate: false,
                    syntax_precheck_failed: true,
                    verifier_exit_codes: Vec::new(),
                    gate_failure_reasons: reasons.clone(),
                    checker_passed: false,
                };
                state.record_repair_diagnostic(&milestone.id, rec.to_state_log());
                let _ = save_workspace_state(project_dir, state);
                progress.repair_finished(&milestone.id, &rec);
                attempts.push(rec);
                transient_feedback = Some(reasons.join("\n"));
                continue;
            }

            // 8. Apply permitted edits & run full MilestoneChecker verification.
            let allowed_targets = if self.config.enforce_target_files {
                Some(milestone.target_files.as_slice())
            } else {
                None
            };
            progress.check()?;
            if let Err(err) = apply_edits_safely(
                project_dir,
                &edits,
                &workspace_spec.locked_paths,
                allowed_targets,
            ) {
                state.record_failed_hash(patch_hash.clone());
                for &id in &repair_log_ids {
                    let _ = search.record_checker_outcome(id, false);
                }
                let reason = format!("edit path policy violation: {err}");
                let rec = RepairAttemptRecord {
                    attempt,
                    escalation_level: level,
                    parsed_errors,
                    ast_slice,
                    repair_query,
                    repair_hits_count: repair_res.hits.len(),
                    related_prereqs_count: expanded_prereqs.len(),
                    repair_log_ids,
                    parse_ok: true,
                    parse_error: None,
                    path_check_ok: false,
                    patch_hash: Some(patch_hash),
                    skipped_duplicate: false,
                    syntax_precheck_failed: false,
                    verifier_exit_codes: Vec::new(),
                    gate_failure_reasons: vec![reason.clone()],
                    checker_passed: false,
                };
                state.record_repair_diagnostic(&milestone.id, rec.to_state_log());
                let _ = save_workspace_state(project_dir, state);
                progress.repair_finished(&milestone.id, &rec);
                attempts.push(rec);
                transient_feedback = Some(reason);
                continue;
            }

            let check = checker.verify_milestone_observed(
                project_dir,
                workspace_spec,
                language,
                milestone,
                checkpoint_commit,
                shadow_git,
                search,
                &repair_log_ids,
                state,
                true,
                progress,
                Some(attempt),
            )?;

            let passed = check.passed;
            let verifier_exit_codes: Vec<i32> =
                check.command_results.iter().map(|c| c.exit_code).collect();
            let gate_failure_reasons: Vec<String> =
                check.failures.iter().map(ToString::to_string).collect();
            let rec = RepairAttemptRecord {
                attempt,
                escalation_level: level,
                parsed_errors,
                ast_slice,
                repair_query,
                repair_hits_count: repair_res.hits.len(),
                related_prereqs_count: expanded_prereqs.len(),
                repair_log_ids,
                parse_ok: true,
                parse_error: None,
                path_check_ok: true,
                patch_hash: Some(patch_hash.clone()),
                skipped_duplicate: false,
                syntax_precheck_failed: false,
                verifier_exit_codes,
                gate_failure_reasons,
                checker_passed: passed,
            };
            state.record_repair_diagnostic(&milestone.id, rec.to_state_log());
            save_workspace_state(project_dir, state)?;
            progress.repair_finished(&milestone.id, &rec);
            attempts.push(rec);

            if passed {
                return Ok(RepairOutcome {
                    recovered: true,
                    attempts,
                    final_check: Some(check),
                    rolled_back_to: None,
                });
            }

            // Record failed patch hash and update real verifier state for the next escalated attempt.
            state.record_failed_hash(patch_hash);
            save_workspace_state(project_dir, state)?;
            last_verifier_stderr = check.combined_stderr;
            last_verifier_stdout = check.combined_stdout;
            last_verifier_failures = check.failures;
            transient_feedback = None;
        }

        // 9. Retries exhausted -> clean rollback via `.sisu/shadow.git` and persist terminal state.
        progress.check()?;
        let rolled_head = shadow_git.rollback(checkpoint_commit)?;
        let last_attempt = attempts.last();
        let last_summary = last_attempt
            .and_then(|a| a.gate_failure_reasons.first().cloned())
            .unwrap_or_else(|| "repair retries exhausted".to_owned());
        let detailed_summary = if last_attempt.is_some_and(|a| a.skipped_duplicate) {
            match last_verifier_failures.first() {
                Some(verifier_fail) => {
                    format!("{last_summary} (last verifier failure: {verifier_fail})")
                }
                None => last_summary,
            }
        } else {
            last_summary
        };
        state.record_phase_failure(
            Some(&milestone.id),
            ExecutionPhase::Repair.as_str(),
            format!(
                "rolled back to {rolled_head} after {} attempts: {detailed_summary}",
                attempts.len()
            ),
            last_patch_hash,
            true,
        );
        save_workspace_state(project_dir, state)?;

        Ok(RepairOutcome {
            recovered: false,
            attempts,
            final_check: None,
            rolled_back_to: Some(rolled_head),
        })
    }
}

fn read_full_target_files(project_dir: &Path, target_files: &[String]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for rel in target_files {
        if let Ok(norm) = normalize_rel_path(rel) {
            if let Ok(content) = std::fs::read_to_string(project_dir.join(&norm)) {
                out.push((norm, content));
            }
        }
    }
    out
}

fn precheck_edits_syntax(edits: &[FileEdit]) -> Vec<MilestoneGateFailure> {
    let mut failures = Vec::new();
    for edit in edits {
        let res = check_syntax(Path::new(&edit.path), &edit.content);
        if res.has_error {
            for site in res.errors {
                failures.push(MilestoneGateFailure::SyntaxError {
                    file: edit.path.clone(),
                    line: site.line,
                    message: format!(
                        "syntax pre-check failed ({} near '{}')",
                        if site.is_missing {
                            "missing token"
                        } else {
                            "syntax error"
                        },
                        site.snippet
                    ),
                });
            }
        }
    }
    failures
}

/// Parse compiler/runtime/test `stderr` + `stdout` + checker gate failures into
/// normalized [`StructuredError`] records across Python, Rust, TypeScript, and
/// generic tools.
pub fn parse_diagnostics(
    stderr: &str,
    stdout: &str,
    gate_failures: &[MilestoneGateFailure],
    default_file: Option<&str>,
) -> Vec<StructuredError> {
    parse_diagnostics_in_workspace(None, &[], stderr, stdout, gate_failures, default_file)
}

/// Workspace-aware diagnostic parser that prefers the deepest editable workspace
/// stack frame (`file` inside `project_dir`, outside `locked_paths` and external
/// dependency/venv directories) over external library/dependency frames while
/// preserving external exception/error details and diagnostic codes.
pub fn parse_diagnostics_in_workspace(
    project_dir: Option<&Path>,
    locked_paths: &[String],
    stderr: &str,
    stdout: &str,
    gate_failures: &[MilestoneGateFailure],
    default_file: Option<&str>,
) -> Vec<StructuredError> {
    let mut errors = Vec::new();

    // 1. Convert explicit AST/checker gate failures first when present.
    for failure in gate_failures {
        match failure {
            MilestoneGateFailure::SyntaxError {
                file,
                line,
                message,
            } => {
                errors.push(StructuredError {
                    error_type: "SyntaxError".to_owned(),
                    code: None,
                    file: Some(file.clone()),
                    line: Some(*line),
                    symbol: None,
                    message: message.clone(),
                    detail_tokens: Vec::new(),
                });
            }
            MilestoneGateFailure::MissingOrStubSymbol {
                symbol,
                target_files,
                reason,
            } => {
                errors.push(StructuredError {
                    error_type: "StubOrMissingSymbol".to_owned(),
                    code: None,
                    file: target_files.first().cloned(),
                    line: Some(1),
                    symbol: Some(symbol.clone()),
                    message: reason.clone(),
                    detail_tokens: vec![symbol.clone()],
                });
            }
            _ => {}
        }
    }

    // 2. Parse tool stderr/stdout across Python, Rust, TypeScript, and generic formats.
    let combined = if stdout.trim().is_empty() {
        stderr.to_owned()
    } else if stderr.trim().is_empty() {
        stdout.to_owned()
    } else {
        format!("{stderr}\n{stdout}")
    };
    errors.extend(parse_stderr_errors_in_workspace(
        &combined,
        project_dir,
        locked_paths,
        default_file,
    ));

    if errors.is_empty() {
        errors.push(StructuredError {
            error_type: "VerificationError".to_owned(),
            code: None,
            file: default_file.map(str::to_owned),
            line: Some(1),
            symbol: None,
            message: combined
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("verification failed")
                .trim()
                .to_owned(),
            detail_tokens: Vec::new(),
        });
    }

    errors
}

/// Generic multi-language parser extracting `(error_type, code, file, line, symbol, message, detail_tokens)`
/// from Python tracebacks/pyright/pytest, Rust `rustc`/`cargo`, and TypeScript `tsc`.
pub fn parse_stderr_errors(text: &str, default_file: Option<&str>) -> Vec<StructuredError> {
    parse_stderr_errors_in_workspace(text, None, &[], default_file)
}

#[derive(Debug, Clone)]
struct StackFrame {
    file: String,
    line: usize,
    symbol: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FrameClassification {
    /// File is inside the workspace root, outside `locked_paths` and dependency directories.
    EditableWorkspace(String),
    /// File is inside the workspace root, but belongs to a locked path (e.g. `tests/`, `.sisu/`).
    LockedWorkspace(String),
    /// File belongs to a virtual environment, dependency cache, stdlib, or external directory.
    External(String),
}

const EXTERNAL_PATH_SEGMENTS: &[&str] = &[
    ".venv",
    "venv",
    "site-packages",
    "dist-packages",
    "node_modules",
    "target",
    ".cargo",
    ".rustup",
    "vendor",
    "__pypackages__",
    ".tox",
    ".nox",
    ".pytest_cache",
];

const EXTERNAL_ABSOLUTE_PREFIXES: &[&str] = &[
    "/usr/lib/",
    "/usr/local/lib/",
    "/opt/homebrew/",
    "/library/frameworks/",
    "/system/library/",
];

/// Workspace-aware multi-language stderr/traceback parser.
pub fn parse_stderr_errors_in_workspace(
    text: &str,
    project_dir: Option<&Path>,
    locked_paths: &[String],
    default_file: Option<&str>,
) -> Vec<StructuredError> {
    let mut errors = Vec::new();
    let lines: Vec<&str> = text.lines().collect();

    // Collect ordered stack frames for the active traceback so we can choose the
    // deepest editable workspace frame rather than an external dependency frame.
    let mut current_frames: Vec<StackFrame> = Vec::new();
    let mut idx = 0usize;

    while idx < lines.len() {
        let line = lines[idx].trim();
        if line.is_empty() {
            idx += 1;
            continue;
        }

        if line.starts_with("Traceback (most recent call last):") {
            current_frames.clear();
            idx += 1;
            continue;
        }

        // Python traceback frame: `File "src/app.py", line 14, in validate`
        // or pytest compact frame: `src/app.py:14: in validate`
        if let Some(frame) =
            parse_python_traceback_frame(line).or_else(|| parse_pytest_compact_frame(line))
        {
            current_frames.push(frame);
            idx += 1;
            continue;
        }

        // Rust compiler diagnostic: `error[E0382]: borrow of moved value: \`x\``
        if let Some(mut err) = parse_rust_error_header(line) {
            for next in lines.iter().skip(idx + 1).take(4) {
                if let Some((f, l)) = parse_rust_arrow_location(next.trim()) {
                    err.file = Some(normalize_diagnostic_file(&f, project_dir));
                    err.line = Some(l);
                    break;
                }
            }
            if err.file.is_none() {
                err.file = default_file.map(str::to_owned);
            }
            errors.push(err);
            idx += 1;
            continue;
        }

        // TypeScript tsc diagnostic: `src/app.ts(10,5): error TS2339: ...` or `src/app.ts:10:5 - error TS2339: ...`
        if let Some(mut err) = parse_typescript_error(line) {
            if let Some(f) = err.file.take() {
                err.file = Some(normalize_diagnostic_file(&f, project_dir));
            }
            errors.push(err);
            idx += 1;
            continue;
        }

        // Pyright diagnostic: `src/app.py:14:5 - error: ...`
        if let Some(mut err) = parse_pyright_error(line) {
            if let Some(f) = err.file.take() {
                err.file = Some(normalize_diagnostic_file(&f, project_dir));
            }
            errors.push(err);
            idx += 1;
            continue;
        }

        // Runtime exception line: `AttributeError: ...`, `pkg.errors.CustomUserError: ...`,
        // `E   ValidationError: ...`, or Node `TypeError: ...`.
        if let Some(mut err) = parse_python_exception_line(line) {
            // Look ahead for multi-line exception details (field names, `[type=...]`,
            // diagnostic phrases, error-code URL slugs) or JS/TS `at ...` stack frames.
            let (consumed_until, lookahead_frames) =
                collect_exception_continuation(&lines, idx + 1, &mut err);

            let frames_slice: &[StackFrame] = if !current_frames.is_empty() {
                &current_frames
            } else {
                &lookahead_frames
            };

            if let Some(chosen) =
                select_best_frame(frames_slice, project_dir, locked_paths, default_file)
            {
                err.file = Some(chosen.file);
                err.line = Some(chosen.line);
                if let Some(sym) = chosen.symbol {
                    if err.symbol.is_none() {
                        err.symbol = Some(sym);
                    } else if err.symbol.as_deref() != Some(sym.as_str()) {
                        push_unique_token(&mut err.detail_tokens, sym);
                    }
                }
            } else if err.file.is_none() {
                err.file = default_file.map(str::to_owned);
            }

            errors.push(err);
            current_frames.clear();
            idx = consumed_until;
            continue;
        }

        idx += 1;
    }

    errors
}

fn select_best_frame(
    frames: &[StackFrame],
    project_dir: Option<&Path>,
    locked_paths: &[String],
    default_file: Option<&str>,
) -> Option<StackFrame> {
    if frames.is_empty() {
        return None;
    }

    let mut editable: Option<StackFrame> = None;
    let mut locked: Option<StackFrame> = None;
    let mut external: Option<StackFrame> = None;

    // Walk from deepest (innermost) frame outward so we pick the deepest editable frame.
    for frame in frames.iter().rev() {
        match classify_frame_path(&frame.file, project_dir, locked_paths) {
            FrameClassification::EditableWorkspace(rel) => {
                editable = Some(StackFrame {
                    file: rel,
                    line: frame.line,
                    symbol: frame.symbol.clone(),
                });
                break;
            }
            FrameClassification::LockedWorkspace(rel) => {
                if locked.is_none() {
                    locked = Some(StackFrame {
                        file: rel,
                        line: frame.line,
                        symbol: frame.symbol.clone(),
                    });
                }
            }
            FrameClassification::External(raw) => {
                if external.is_none() {
                    external = Some(StackFrame {
                        file: raw,
                        line: frame.line,
                        symbol: frame.symbol.clone(),
                    });
                }
            }
        }
    }

    if editable.is_some() {
        return editable;
    }

    // If only external/locked frames appeared and we have an editable milestone default file,
    // prefer the milestone default file over slicing into an external dependency or locked test.
    if let Some(df) = default_file {
        if !is_path_locked(df, locked_paths) {
            return Some(StackFrame {
                file: df.to_owned(),
                line: 1,
                symbol: locked
                    .as_ref()
                    .and_then(|f| f.symbol.clone())
                    .or_else(|| external.as_ref().and_then(|f| f.symbol.clone())),
            });
        }
    }

    locked.or(external)
}

fn classify_frame_path(
    raw_file: &str,
    project_dir: Option<&Path>,
    locked_paths: &[String],
) -> FrameClassification {
    let trimmed = raw_file.trim();
    if trimmed.is_empty() || trimmed.starts_with('<') {
        return FrameClassification::External(trimmed.to_owned());
    }

    // Resolve to a workspace-relative path whenever possible.
    let maybe_rel = resolve_relative_to_project(trimmed, project_dir);

    let Some(rel) = maybe_rel else {
        return FrameClassification::External(trimmed.to_owned());
    };

    if has_external_dep_segment(&rel) {
        return FrameClassification::External(trimmed.to_owned());
    }

    if is_path_locked(&rel, locked_paths) {
        return FrameClassification::LockedWorkspace(rel);
    }

    FrameClassification::EditableWorkspace(rel)
}

fn resolve_relative_to_project(raw_file: &str, project_dir: Option<&Path>) -> Option<String> {
    let path = Path::new(raw_file);
    if path.is_absolute() {
        let proj = project_dir?;
        if let Ok(stripped) = path.strip_prefix(proj) {
            return normalize_rel_path(&stripped.to_string_lossy().replace('\\', "/")).ok();
        }
        // Handle macOS symlink aliases such as `/tmp` -> `/private/tmp` or `/var` -> `/private/var`.
        let canon_proj = std::fs::canonicalize(proj).ok()?;
        if let Ok(canon_file) = std::fs::canonicalize(path) {
            if let Ok(stripped) = canon_file.strip_prefix(&canon_proj) {
                return normalize_rel_path(&stripped.to_string_lossy().replace('\\', "/")).ok();
            }
        }
        // Even if the file was deleted/unwritten, canonicalize its nearest existing ancestor.
        let mut cursor = path;
        let mut tail_parts: Vec<String> = Vec::new();
        while let Some(name) = cursor.file_name() {
            tail_parts.push(name.to_string_lossy().into_owned());
            let Some(parent) = cursor.parent() else {
                break;
            };
            if let Ok(canon_parent) = std::fs::canonicalize(parent) {
                if let Ok(mut rel) = canon_parent
                    .strip_prefix(&canon_proj)
                    .map(Path::to_path_buf)
                {
                    for seg in tail_parts.iter().rev() {
                        rel.push(seg);
                    }
                    return normalize_rel_path(&rel.to_string_lossy().replace('\\', "/")).ok();
                }
                break;
            }
            cursor = parent;
        }
        return None;
    }

    // Relative path without absolute prefix: check common system prefixes just in case.
    let lower = raw_file.to_ascii_lowercase();
    if EXTERNAL_ABSOLUTE_PREFIXES
        .iter()
        .any(|p| lower.starts_with(p))
    {
        return None;
    }

    normalize_rel_path(&raw_file.replace('\\', "/")).ok()
}

fn normalize_diagnostic_file(raw_file: &str, project_dir: Option<&Path>) -> String {
    resolve_relative_to_project(raw_file, project_dir).unwrap_or_else(|| raw_file.trim().to_owned())
}

fn has_external_dep_segment(rel_path: &str) -> bool {
    rel_path.split('/').any(|seg| {
        let lower = seg.to_ascii_lowercase();
        EXTERNAL_PATH_SEGMENTS.iter().any(|ext| *ext == lower)
    })
}

fn parse_python_traceback_frame(line: &str) -> Option<StackFrame> {
    let rest = line.strip_prefix("File \"")?;
    let quote_end = rest.find('"')?;
    let file = rest[..quote_end].to_owned();
    let after_file = &rest[quote_end + 1..];
    let line_marker = after_file.find("line ")?;
    let after_line = &after_file[line_marker + 5..];
    let digits: String = after_line
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    let line_no = digits.parse::<usize>().ok()?;
    let symbol = after_line
        .split_once(", in ")
        .map(|(_, sym)| sym.trim().to_owned())
        .filter(|s| !s.is_empty() && s != "<module>");
    Some(StackFrame {
        file,
        line: line_no,
        symbol,
    })
}

/// Parse pytest compact stack frame lines such as `src/models.py:22: in parse_order`.
fn parse_pytest_compact_frame(line: &str) -> Option<StackFrame> {
    let (loc, sym_raw) = line.split_once(": in ")?;
    let (file_raw, line_raw) = loc.rsplit_once(':')?;
    let file = file_raw.trim();
    if file.is_empty() || file.contains(' ') {
        return None;
    }
    let line_no = line_raw.trim().parse::<usize>().ok()?;
    let symbol = {
        let s = sym_raw.trim();
        if s.is_empty() || s == "<module>" {
            None
        } else {
            Some(s.to_owned())
        }
    };
    Some(StackFrame {
        file: file.to_owned(),
        line: line_no,
        symbol,
    })
}

/// Parse JS/TS/Node stack trace lines such as `at fnName (/path/file.ts:42:9)` or `at /path/file.ts:42:9`.
fn parse_js_stack_frame(line: &str) -> Option<StackFrame> {
    let rest = line.trim().strip_prefix("at ")?.trim();
    let (symbol, loc) = if let Some((sym_part, paren_rest)) = rest.split_once('(') {
        let inside = paren_rest.strip_suffix(')')?.trim();
        let sym = sym_part.trim();
        let sym_opt = if sym.is_empty() || sym == "<anonymous>" {
            None
        } else {
            Some(sym.to_owned())
        };
        (sym_opt, inside)
    } else {
        (None, rest)
    };

    let mut parts = loc.rsplitn(3, ':');
    let _col = parts.next()?.parse::<usize>().ok()?;
    let line_no = parts.next()?.parse::<usize>().ok()?;
    let file = parts.next()?.trim();
    if file.is_empty() {
        return None;
    }
    Some(StackFrame {
        file: file.to_owned(),
        line: line_no,
        symbol,
    })
}

fn strip_pytest_e_prefix(raw: &str) -> &str {
    let trimmed = raw.trim_start();
    if let Some(rest) = trimmed.strip_prefix("E   ") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("E\t") {
        rest
    } else {
        raw
    }
}

fn collect_exception_continuation(
    lines: &[&str],
    start_idx: usize,
    err: &mut StructuredError,
) -> (usize, Vec<StackFrame>) {
    let mut cursor = start_idx;
    let mut blank_run = 0usize;
    let mut lookahead_frames = Vec::new();
    let max_idx = (start_idx + 32).min(lines.len());

    while cursor < max_idx {
        let raw_line = lines[cursor];
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            blank_run += 1;
            if blank_run >= 2 {
                break;
            }
            cursor += 1;
            continue;
        }
        blank_run = 0;

        if trimmed.starts_with("Traceback (most recent call last):")
            || trimmed.starts_with("____")
            || trimmed.starts_with("====")
            || trimmed.starts_with("----")
            || trimmed.starts_with("FAILED ")
            || trimmed.starts_with("ERROR ")
            || parse_python_traceback_frame(trimmed).is_some()
            || parse_pytest_compact_frame(trimmed).is_some()
        {
            break;
        }

        // JS/TS stack frame following an error line (`at fn (/path/file.ts:42:9)`).
        if let Some(js_frame) = parse_js_stack_frame(trimmed) {
            lookahead_frames.push(js_frame);
            cursor += 1;
            continue;
        }

        let content_raw = strip_pytest_e_prefix(raw_line);
        let content = content_raw.trim();
        if content.is_empty() {
            cursor += 1;
            continue;
        }

        // Stop if a new unindented exception line starts.
        let is_pytest_e = raw_line.trim_start().starts_with("E   ");
        if !is_pytest_e
            && !raw_line.starts_with(' ')
            && parse_python_exception_line(content).is_some()
        {
            break;
        }

        // 1. Extract error-code URL slugs (e.g. `https://.../u/validate-by-alias-and-name-false`
        // or `https://.../v/missing`).
        if let Some(slug) = extract_url_error_slug(content) {
            if err.code.is_none() {
                err.code = Some(slug.clone());
            }
            push_unique_token(&mut err.detail_tokens, slug);
            cursor += 1;
            continue;
        }

        // 2. Extract bracketed diagnostic lines such as:
        //    `Field required [type=missing, input_value=..., input_type=dict]`
        //    `Input should be greater than 0 [type=greater_than, ...]`
        //    `Extra inputs are not permitted [type=extra_forbidden, ...]`
        if let (Some(open_br), Some(close_br)) = (content.find('['), content.rfind(']')) {
            if open_br < close_br {
                let phrase = content[..open_br].trim();
                let inside = &content[open_br + 1..close_br];
                let mut found_kv_code = false;

                for part in inside.split(',') {
                    let Some((k, v)) = part.split_once('=') else {
                        continue;
                    };
                    let key = k.trim().to_ascii_lowercase();
                    let val = v.trim().trim_matches(|c| c == '\'' || c == '"' || c == '`');
                    if matches!(key.as_str(), "type" | "code" | "error_type" | "error_code")
                        && !val.is_empty()
                    {
                        found_kv_code = true;
                        if err.code.is_none() {
                            err.code = Some(val.to_owned());
                        }
                        push_unique_token(&mut err.detail_tokens, val.to_owned());
                    }
                }

                if found_kv_code {
                    if !phrase.is_empty() {
                        push_unique_token(&mut err.detail_tokens, phrase.to_owned());
                        append_message_detail(&mut err.message, phrase);
                    }
                    for tok in extract_all_quoted_symbols(content) {
                        push_unique_token(&mut err.detail_tokens, tok);
                    }
                    cursor += 1;
                    continue;
                }
            }
        }

        // 3. Standalone field/target path line (e.g. `orderId`, `limit`, `items.0.price`).
        if looks_like_field_location_line(content) {
            let leaf = content.rsplit('.').next().unwrap_or(content).to_owned();
            push_unique_token(&mut err.detail_tokens, content.to_owned());
            if leaf != content {
                push_unique_token(&mut err.detail_tokens, leaf.clone());
            }
            if err.symbol.is_none() {
                err.symbol = Some(leaf);
            }
            cursor += 1;
            continue;
        }

        // 4. Generic continuation line: preserve any quoted/backticked identifiers & concise message.
        for tok in extract_all_quoted_symbols(content) {
            push_unique_token(&mut err.detail_tokens, tok);
        }
        append_message_detail(&mut err.message, content);
        cursor += 1;
    }

    (cursor, lookahead_frames)
}

fn extract_url_error_slug(line: &str) -> Option<String> {
    let url_start = line.find("https://").or_else(|| line.find("http://"))?;
    let url_token = line[url_start..]
        .split_whitespace()
        .next()?
        .trim_end_matches(|c: char| matches!(c, ')' | ']' | '.' | ',' | ';' | '\'' | '"'));
    let path_part = url_token.split('?').next()?.split('#').next()?;
    let seg = path_part.rsplit('/').next()?.trim();
    if seg.is_empty() || seg.len() > 80 {
        return None;
    }
    // Skip generic documentation root segments or bare version numbers.
    if seg.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        || matches!(
            seg.to_ascii_lowercase().as_str(),
            "docs" | "index" | "errors"
        )
    {
        return None;
    }
    let valid = seg
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    valid.then(|| seg.to_owned())
}

fn looks_like_field_location_line(s: &str) -> bool {
    if s.is_empty() || s.len() > 80 || s.contains(' ') {
        return false;
    }
    let first = s.as_bytes()[0];
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'-')
}

fn append_message_detail(message: &mut String, detail: &str) {
    const MAX_MESSAGE_CHARS: usize = 420;
    let trimmed = detail.trim();
    if trimmed.is_empty() || message.contains(trimmed) {
        return;
    }
    if message.len() >= MAX_MESSAGE_CHARS {
        return;
    }
    if !message.is_empty() {
        message.push_str(" | ");
    }
    let remaining = MAX_MESSAGE_CHARS.saturating_sub(message.len());
    if trimmed.len() <= remaining {
        message.push_str(trimmed);
    } else {
        let mut cut = remaining;
        while cut > 0 && !trimmed.is_char_boundary(cut) {
            cut -= 1;
        }
        message.push_str(&trimmed[..cut]);
    }
}

fn push_unique_token(tokens: &mut Vec<String>, token: String) {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return;
    }
    if !tokens.iter().any(|t| t.eq_ignore_ascii_case(trimmed)) {
        tokens.push(trimmed.to_owned());
    }
}

fn parse_python_exception_line(line: &str) -> Option<StructuredError> {
    // Handle pytest's leading `E   ` prefix on failure lines.
    let cleaned = strip_pytest_e_prefix(line).trim();
    let (lhs, rhs) = cleaned.split_once(':')?;
    let candidate = lhs.trim();
    if candidate.is_empty() || candidate.contains(' ') {
        return None;
    }
    let short_name = candidate.rsplit('.').next().unwrap_or(candidate);
    let looks_like_exc = short_name.ends_with("Error")
        || short_name.ends_with("Exception")
        || short_name.ends_with("Warning");
    if !looks_like_exc {
        return None;
    }
    let message = rhs.trim().to_owned();
    let quoted_syms = extract_all_quoted_symbols(&message);
    let symbol = quoted_syms.first().cloned();
    let mut detail_tokens = Vec::new();
    for tok in quoted_syms {
        push_unique_token(&mut detail_tokens, tok);
    }
    Some(StructuredError {
        error_type: short_name.to_owned(),
        code: None,
        file: None,
        line: None,
        symbol,
        message,
        detail_tokens,
    })
}

fn parse_rust_error_header(line: &str) -> Option<StructuredError> {
    if let Some(rest) = line.strip_prefix("error[") {
        let close = rest.find("]:")?;
        let code = rest[..close].trim().to_owned();
        let message = rest[close + 2..].trim().to_owned();
        let quoted_syms = extract_all_quoted_symbols(&message);
        let symbol = quoted_syms.first().cloned();
        let mut detail_tokens = vec![code.clone()];
        for tok in quoted_syms {
            push_unique_token(&mut detail_tokens, tok);
        }
        return Some(StructuredError {
            error_type: "RustCompileError".to_owned(),
            code: Some(code),
            file: None,
            line: None,
            symbol,
            message,
            detail_tokens,
        });
    }
    if let Some(rest) = line.strip_prefix("error:") {
        let message = rest.trim().to_owned();
        if message.starts_with("could not compile") || message.starts_with("aborting due to") {
            return None;
        }
        let quoted_syms = extract_all_quoted_symbols(&message);
        let symbol = quoted_syms.first().cloned();
        return Some(StructuredError {
            error_type: "RustCompileError".to_owned(),
            code: None,
            file: None,
            line: None,
            symbol,
            message,
            detail_tokens: quoted_syms,
        });
    }
    None
}

fn parse_rust_arrow_location(line: &str) -> Option<(String, usize)> {
    let rest = line.strip_prefix("--> ")?;
    let mut parts = rest.rsplitn(3, ':');
    let _col = parts.next()?;
    let line_str = parts.next()?;
    let file = parts.next()?.trim().to_owned();
    let line_no = line_str.trim().parse::<usize>().ok()?;
    Some((file, line_no))
}

fn parse_typescript_error(line: &str) -> Option<StructuredError> {
    let marker = line.find("error TS")?;
    let loc_part = line[..marker].trim().trim_end_matches([':', '-', ' ']);
    let after_err = &line[marker + 6..]; // starts at `TS2339: ...`
    let (code, msg) = after_err.split_once(':')?;

    let (file, line_no) = if let Some((f, paren)) = loc_part.split_once('(') {
        let num: String = paren.chars().take_while(|c| c.is_ascii_digit()).collect();
        (f.trim().to_owned(), num.parse::<usize>().ok())
    } else {
        let mut parts = loc_part.rsplitn(3, ':');
        let _col = parts.next();
        let l = parts.next().and_then(|s| s.trim().parse::<usize>().ok());
        let f = parts.next().unwrap_or(loc_part).trim().to_owned();
        (f, l)
    };

    let code_str = code.trim().to_owned();
    let message = msg.trim().to_owned();
    let quoted_syms = extract_all_quoted_symbols(&message);
    let symbol = quoted_syms.first().cloned();
    let mut detail_tokens = vec![code_str.clone()];
    for tok in quoted_syms {
        push_unique_token(&mut detail_tokens, tok);
    }
    Some(StructuredError {
        error_type: "TypeScriptError".to_owned(),
        code: Some(code_str),
        file: if file.is_empty() { None } else { Some(file) },
        line: line_no,
        symbol,
        message,
        detail_tokens,
    })
}

fn parse_pyright_error(line: &str) -> Option<StructuredError> {
    let (loc, msg) = line.split_once(" - error:")?;
    let mut parts = loc.rsplitn(3, ':');
    let _col = parts.next()?;
    let line_no = parts.next()?.trim().parse::<usize>().ok()?;
    let file = parts.next()?.trim().to_owned();
    let message = msg.trim().to_owned();
    let quoted_syms = extract_all_quoted_symbols(&message);
    let symbol = quoted_syms.first().cloned();

    // Extract optional trailing Pyright diagnostic rule name such as `(reportAttributeAccessIssue)`.
    let rule_code = message
        .rfind('(')
        .and_then(|start| message[start + 1..].strip_suffix(')'))
        .map(str::trim)
        .filter(|rule| !rule.is_empty() && !rule.contains(' ') && rule.starts_with("report"))
        .map(str::to_owned);

    let mut detail_tokens = Vec::new();
    if let Some(ref rule) = rule_code {
        push_unique_token(&mut detail_tokens, rule.clone());
    }
    for tok in quoted_syms {
        push_unique_token(&mut detail_tokens, tok);
    }
    Some(StructuredError {
        error_type: "PyrightError".to_owned(),
        code: rule_code,
        file: Some(file),
        line: Some(line_no),
        symbol,
        message,
        detail_tokens,
    })
}

fn extract_all_quoted_symbols(message: &str) -> Vec<String> {
    let mut out = Vec::new();
    for delim in ['`', '\''] {
        let mut rest = message;
        while let Some(start) = rest.find(delim) {
            let after_start = &rest[start + 1..];
            let Some(end) = after_start.find(delim) else {
                break;
            };
            let tok = after_start[..end].trim();
            if !tok.is_empty() && tok.len() <= 64 && !tok.contains(' ') {
                push_unique_token(&mut out, tok.to_owned());
            }
            rest = &after_start[end + 1..];
        }
    }
    out
}

const INTERNAL_CHECKER_ERROR_TYPES: &[&str] = &[
    "StubOrMissingSymbol",
    "VerificationError",
    "EmptyDiff",
    "MissingTargetFile",
];

fn is_internal_checker_error_type(err_type: &str) -> bool {
    INTERNAL_CHECKER_ERROR_TYPES
        .iter()
        .any(|internal| internal.eq_ignore_ascii_case(err_type.trim()))
}

fn sanitize_repair_message_for_query(raw: &str) -> String {
    let mut cleaned = raw.to_owned();
    for phrase in [
        "symbol declaration not found in target_files",
        "failed AST verification in",
        "no workspace changes detected in shadow.git",
        "StubOrMissingSymbol",
        "VerificationError",
        "MissingTargetFile",
        "EmptyDiff",
    ] {
        cleaned = cleaned.replace(phrase, " ");
    }
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Build the search query passed to `sisu_search::repair_lookup`, preserving
/// real compiler/runtime exception names, specific diagnostic codes/phrases
/// (`detail_tokens`), target symbols, and progressively escalated AST symbols
/// while stripping internal checker enum names so they never false-match domain
/// keywords in `sisu_search`.
pub fn build_repair_query(
    errors: &[StructuredError],
    ast_slice: Option<&RepairAstSlice>,
    level: EscalationLevel,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push_part = |s: &str| {
        let trimmed = s.trim();
        if trimmed.is_empty() || is_internal_checker_error_type(trimmed) {
            return;
        }
        if seen.insert(trimmed.to_ascii_lowercase()) {
            parts.push(trimmed.to_owned());
        }
    };

    for err in errors.iter().take(2) {
        let is_internal = is_internal_checker_error_type(&err.error_type);
        if !is_internal {
            push_part(&err.error_type);
        }
        if let Some(code) = &err.code {
            push_part(code);
        }
        if let Some(sym) = &err.symbol {
            push_part(sym);
        }
        for tok in &err.detail_tokens {
            let clean_tok = sanitize_repair_message_for_query(tok);
            if !clean_tok.is_empty() {
                push_part(&clean_tok);
            }
        }
        let clean_msg = sanitize_repair_message_for_query(&err.message);
        if !clean_msg.is_empty() && !is_internal {
            push_part(&clean_msg);
        }
    }

    if let Some(slice) = ast_slice {
        // Widen query progressively with extracted scope/container symbols on Attempts 2 & 3.
        let sym_budget = match level {
            EscalationLevel::LocalSlice => 3,
            EscalationLevel::EnclosingScope => 8,
            EscalationLevel::ParentContainer => 15,
        };
        for sym in slice.extracted_symbols.iter().take(sym_budget) {
            push_part(sym);
        }
    }

    parts.join(" ")
}

/// Compute a normalized, language-agnostic signature for the current failure so
/// consecutive attempts hitting the same error trigger strategy-shift guidance.
fn compute_error_signature(
    errors: &[StructuredError],
    failures: &[MilestoneGateFailure],
) -> String {
    if let Some(err) = errors.first() {
        let first_line = err
            .message
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let capped: String = first_line.chars().take(120).collect();
        return format!(
            "{}|{}|{}|{}",
            err.error_type.to_ascii_lowercase(),
            err.code.as_deref().unwrap_or("").to_ascii_lowercase(),
            err.symbol.as_deref().unwrap_or("").to_ascii_lowercase(),
            capped
        );
    }
    failures
        .first()
        .map(|f| {
            f.to_string()
                .to_ascii_lowercase()
                .chars()
                .take(160)
                .collect()
        })
        .unwrap_or_default()
}

/// Format concise 1-line summaries of prior failed repair attempts (status tag,
/// short patch hash, and exact gate/parse error) for anti-repeat prompt context.
fn format_prior_attempt_failures(prior_attempts: &[RepairAttemptRecord]) -> Vec<String> {
    prior_attempts
        .iter()
        .map(|rec| {
            let kind = if rec.skipped_duplicate {
                "DUPLICATE"
            } else if !rec.parse_ok {
                "PARSE"
            } else if rec.syntax_precheck_failed {
                "SYNTAX"
            } else if !rec.path_check_ok {
                "PATH"
            } else {
                "CHECKER"
            };
            let hash_tag = rec
                .patch_hash
                .as_deref()
                .map(|h| format!(" hash {}", &h[..h.len().min(12)]))
                .unwrap_or_default();
            let raw_reason = if let Some(ref pe) = rec.parse_error {
                pe.clone()
            } else if !rec.gate_failure_reasons.is_empty() {
                rec.gate_failure_reasons.join("; ")
            } else {
                "verification failed".to_owned()
            };
            let capped_reason: String = if raw_reason.chars().count() > 240 {
                let mut s: String = raw_reason.chars().take(240).collect();
                s.push_str("...");
                s
            } else {
                raw_reason
            };
            format!(
                "Attempt {} [{kind}{hash_tag}]: {capped_reason}",
                rec.attempt
            )
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub fn build_repair_prompt(
    workspace_spec: &WorkspaceSpec,
    milestone: &PlannedMilestone,
    attempt: u32,
    max_retries: u32,
    level: EscalationLevel,
    errors: &[StructuredError],
    stderr: &str,
    full_targets: &[(String, String)],
    ast_slice: Option<&RepairAstSlice>,
    repair_hits: &[RepairHit],
    expanded_prereqs: &[BuildSnippet],
    failed_hashes: &[String],
) -> String {
    build_repair_prompt_with_history(
        workspace_spec,
        milestone,
        attempt,
        max_retries,
        level,
        errors,
        stderr,
        full_targets,
        ast_slice,
        repair_hits,
        expanded_prereqs,
        failed_hashes,
        &[],
        false,
    )
}

/// Concrete, language-agnostic diagnostic anchor extracted from structured errors
/// and raw verifier `stderr` so Repair prompts highlight the exact fix target
/// (error type/code, file/line, message, and referenced symbols/identifiers).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorAnchor {
    pub error_type: String,
    pub code: Option<String>,
    pub file: Option<String>,
    pub line: Option<usize>,
    pub message: String,
    pub referenced_symbols: Vec<String>,
}

fn is_anchor_stopword(ident: &str) -> bool {
    let lower = ident.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "a" | "an"
            | "and"
            | "as"
            | "assert"
            | "at"
            | "attribute"
            | "bool"
            | "by"
            | "callable"
            | "class"
            | "cls"
            | "def"
            | "dict"
            | "did"
            | "does"
            | "else"
            | "error"
            | "except"
            | "exist"
            | "expected"
            | "false"
            | "file"
            | "float"
            | "fn"
            | "for"
            | "found"
            | "from"
            | "function"
            | "got"
            | "has"
            | "if"
            | "import"
            | "in"
            | "int"
            | "is"
            | "let"
            | "line"
            | "list"
            | "method"
            | "module"
            | "mut"
            | "name"
            | "no"
            | "none"
            | "not"
            | "null"
            | "object"
            | "of"
            | "on"
            | "or"
            | "pass"
            | "property"
            | "pub"
            | "raise"
            | "return"
            | "self"
            | "set"
            | "src"
            | "str"
            | "string"
            | "struct"
            | "tests"
            | "the"
            | "to"
            | "true"
            | "try"
            | "tuple"
            | "type"
            | "undefined"
            | "value"
            | "var"
            | "was"
            | "with"
    )
}

fn push_anchor_symbol(raw: &str, out: &mut Vec<String>, seen: &mut HashSet<String>) {
    if out.len() >= 10 {
        return;
    }
    let cleaned = raw
        .trim()
        .trim_matches(|c| matches!(c, '\'' | '"' | '`' | '(' | ')' | '[' | ']' | ',' | ':' | ';'));
    if cleaned.len() < 2 || cleaned.len() > 64 {
        return;
    }
    if is_internal_checker_error_type(cleaned) || is_anchor_stopword(cleaned) {
        return;
    }
    let first = cleaned.chars().next().unwrap_or('0');
    if !(first.is_ascii_alphabetic() || first == '_') {
        return;
    }
    if !cleaned
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return;
    }
    if seen.insert(cleaned.to_ascii_lowercase()) {
        out.push(cleaned.to_owned());
    }
}

/// Extract quoted/backticked identifiers, dotted member accesses (`obj.member`),
/// and call targets (`ident(`) generically from a diagnostic or failing source line.
fn collect_diagnostic_identifiers(
    text: &str,
    out: &mut Vec<String>,
    seen: &mut HashSet<String>,
) {
    // 1. Quoted or backticked single tokens: `'foo'`, `"foo"`, `` `foo` ``.
    for quote in ['`', '\'', '"'] {
        let mut scan = text;
        while let Some(open) = scan.find(quote) {
            let rest = &scan[open + 1..];
            let Some(close) = rest.find(quote) else {
                break;
            };
            let span = rest[..close].trim();
            if !span.is_empty() && !span.contains(char::is_whitespace) && !span.contains('/') {
                push_anchor_symbol(span, out, seen);
            }
            scan = &rest[close + 1..];
        }
    }

    // 2. Dotted member expressions (`expr.member`) and call targets (`ident(`).
    let bytes = text.as_bytes();
    let is_ident_byte = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'.' && i + 1 < bytes.len() && (bytes[i + 1].is_ascii_alphabetic() || bytes[i + 1] == b'_') {
            let start = i + 1;
            let mut end = start;
            while end < bytes.len() && is_ident_byte(bytes[end]) {
                end += 1;
            }
            let member = &text[start..end];
            // Also grab immediate left-hand identifier if present (e.g. `OrderPatch.model_dump`).
            if i > 0 && is_ident_byte(bytes[i - 1]) {
                let mut lstart = i;
                while lstart > 0 && is_ident_byte(bytes[lstart - 1]) {
                    lstart -= 1;
                }
                let lhs = &text[lstart..i];
                // Skip file extensions like `.py` / `.rs` / `.ts` when lhs is a filename stem.
                let looks_like_file_ext = matches!(
                    member,
                    "py" | "rs" | "ts" | "tsx" | "js" | "jsx" | "json" | "toml" | "md"
                );
                if !looks_like_file_ext {
                    push_anchor_symbol(lhs, out, seen);
                    push_anchor_symbol(member, out, seen);
                }
            } else {
                push_anchor_symbol(member, out, seen);
            }
            i = end;
            continue;
        }

        if bytes[i] == b'(' && i > 0 && is_ident_byte(bytes[i - 1]) {
            let mut lstart = i;
            while lstart > 0 && is_ident_byte(bytes[lstart - 1]) {
                lstart -= 1;
            }
            let callee = &text[lstart..i];
            push_anchor_symbol(callee, out, seen);
        }

        i += 1;
    }
}

/// Extract high-signal failing source/assertion lines from raw `stderr` generically
/// (Python traceback source lines, `assert ...`, pytest `E   ...`, Rust `|` source lines).
fn extract_failing_context_lines_from_stderr(stderr: &str) -> Vec<&str> {
    let lines: Vec<&str> = stderr.lines().collect();
    let mut out = Vec::new();

    for (idx, raw_line) in lines.iter().enumerate() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Source line immediately following a Python traceback frame (`File "...", line N, in ...`).
        if idx > 0 && lines[idx - 1].trim().starts_with("File \"") && !trimmed.starts_with("File \"")
        {
            out.push(trimmed);
            continue;
        }
        if trimmed.starts_with("assert ")
            || trimmed.starts_with("E   ")
            || trimmed.starts_with("AssertionError")
        {
            out.push(trimmed);
            continue;
        }
        // Rust compiler highlighted code line (`14 |     foo.bar()`).
        if let Some((num_part, code_part)) = trimmed.split_once('|') {
            let num_trim = num_part.trim();
            if !num_trim.is_empty()
                && num_trim.chars().all(|c| c.is_ascii_digit())
                && !code_part.trim().is_empty()
            {
                out.push(code_part.trim());
            }
        }
    }

    out
}

/// Extract concrete, language-agnostic [`ErrorAnchor`]s from structured errors
/// and raw `stderr` so Repair prompts clearly pinpoint the exact failure target.
pub fn extract_error_anchors(errors: &[StructuredError], stderr: &str) -> Vec<ErrorAnchor> {
    let mut anchors = Vec::new();
    let context_lines = extract_failing_context_lines_from_stderr(stderr);

    for (idx, err) in errors.iter().take(3).enumerate() {
        let mut syms = Vec::new();
        let mut seen = HashSet::new();

        if let Some(sym) = err.symbol.as_deref() {
            push_anchor_symbol(sym, &mut syms, &mut seen);
        }
        for tok in &err.detail_tokens {
            let cleaned = sanitize_repair_message_for_query(tok);
            if !cleaned.is_empty() && !cleaned.contains(char::is_whitespace) {
                push_anchor_symbol(&cleaned, &mut syms, &mut seen);
            } else if !cleaned.is_empty() {
                collect_diagnostic_identifiers(&cleaned, &mut syms, &mut seen);
            }
        }

        let clean_msg = sanitize_repair_message_for_query(&err.message);
        collect_diagnostic_identifiers(&clean_msg, &mut syms, &mut seen);

        if idx == 0 {
            for ctx_line in &context_lines {
                collect_diagnostic_identifiers(ctx_line, &mut syms, &mut seen);
            }
        }

        let msg_summary = if !clean_msg.is_empty() {
            clean_msg
        } else {
            err.message.trim().to_owned()
        };
        let capped_msg: String = if msg_summary.chars().count() > 220 {
            let mut s: String = msg_summary.chars().take(220).collect();
            s.push_str("...");
            s
        } else {
            msg_summary
        };

        anchors.push(ErrorAnchor {
            error_type: err.error_type.clone(),
            code: err.code.clone(),
            file: err.file.clone(),
            line: err.line,
            message: capped_msg,
            referenced_symbols: syms,
        });
    }

    if anchors.is_empty() && !stderr.trim().is_empty() {
        let fallback_line = stderr
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("")
            .to_owned();
        let mut syms = Vec::new();
        let mut seen = HashSet::new();
        collect_diagnostic_identifiers(&fallback_line, &mut syms, &mut seen);
        for ctx_line in &context_lines {
            collect_diagnostic_identifiers(ctx_line, &mut syms, &mut seen);
        }
        let capped: String = fallback_line.chars().take(220).collect();
        anchors.push(ErrorAnchor {
            error_type: "DiagnosticFailure".to_owned(),
            code: None,
            file: None,
            line: None,
            message: capped,
            referenced_symbols: syms,
        });
    }

    anchors
}

fn format_error_anchor_lines(anchors: &[ErrorAnchor]) -> Vec<String> {
    anchors
        .iter()
        .map(|a| {
            let code_part = a
                .code
                .as_deref()
                .map(|c| format!("[{c}]"))
                .unwrap_or_default();
            let loc_part = match (&a.file, a.line) {
                (Some(f), Some(l)) => format!(" @ {f}:{l}"),
                (Some(f), None) => format!(" @ {f}"),
                _ => String::new(),
            };
            let syms_part = if a.referenced_symbols.is_empty() {
                String::new()
            } else {
                format!(" | symbols: {}", a.referenced_symbols.join(", "))
            };
            format!("- {}{code_part}{loc_part}: {}{syms_part}", a.error_type, a.message)
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub fn build_repair_prompt_with_history(
    workspace_spec: &WorkspaceSpec,
    milestone: &PlannedMilestone,
    attempt: u32,
    max_retries: u32,
    level: EscalationLevel,
    errors: &[StructuredError],
    stderr: &str,
    full_targets: &[(String, String)],
    ast_slice: Option<&RepairAstSlice>,
    repair_hits: &[RepairHit],
    expanded_prereqs: &[BuildSnippet],
    failed_hashes: &[String],
    prior_attempts: &[RepairAttemptRecord],
    repeated_same_error: bool,
) -> String {
    let profile = ModelPromptProfile::from_workspace_spec(workspace_spec);
    let guidance = repair_phase_guidance(&profile, attempt, max_retries);
    let repeated_duplicate = prior_attempts.last().is_some_and(|a| a.skipped_duplicate);
    let prior_failures = format_prior_attempt_failures(prior_attempts);
    let retry_strategy = repair_retry_strategy_guidance(
        &profile,
        repeated_duplicate,
        repeated_same_error,
        failed_hashes,
        &prior_failures,
    );
    let retry_strategy_section = if retry_strategy.is_empty() {
        String::new()
    } else {
        format!("\n\n{retry_strategy}")
    };
    let error_anchors = extract_error_anchors(errors, stderr);
    let anchor_lines = format_error_anchor_lines(&error_anchors);
    let error_anchors_block = format_repair_error_anchors(&anchor_lines);
    let error_anchors_section = if error_anchors_block.is_empty() {
        String::new()
    } else {
        format!("\n\n{error_anchors_block}")
    };
    let err_json = serde_json::to_string_pretty(errors).unwrap_or_else(|_| "[]".to_owned());

    let mut full_files_section = String::new();
    if full_targets.is_empty() {
        full_files_section.push_str("  (target files do not exist on disk yet — create them)\n");
    } else {
        for (path, content) in full_targets {
            full_files_section.push_str(&format!("--- {path} ---\n{content}\n"));
        }
    }

    let slice_section = match ast_slice {
        Some(slice) => {
            let mut s = format!(
                "Highlighted AST focus region ({level}, lines {}-{}, AST: {}):\n",
                slice.start_line, slice.end_line, slice.used_ast
            );
            if let Some(sig) = &slice.scope_signature {
                s.push_str(&format!("Enclosing signature: {sig}\n"));
            }
            if !slice.imports.is_empty() {
                s.push_str(&format!(
                    "Imports in scope:\n  {}\n",
                    slice.imports.join("\n  ")
                ));
            }
            if !slice.locals_and_params.is_empty() {
                s.push_str(&format!(
                    "Parameters & locals:\n  {}\n",
                    slice.locals_and_params.join("\n  ")
                ));
            }
            if !slice.container_members.is_empty() {
                s.push_str(&format!(
                    "Parent container members:\n  {}\n",
                    slice.container_members.join("\n  ")
                ));
            }
            s.push_str(&format!("Focus snippet:\n```\n{}\n```\n", slice.code_slice));
            s
        }
        None => "(no local AST focus slice available)\n".to_owned(),
    };

    let mut knowledge = String::new();
    for hit in repair_hits {
        knowledge.push_str(&format!(
            "### [{}] `{}` ({})\nDesc: {}\nHelper: {}\nError tags: {}\n```\n{}\n```\n",
            hit.index_id,
            hit.symbol,
            hit.kind,
            hit.desc,
            hit.helper,
            hit.error_tags.join(", "),
            hit.code
        ));
    }
    for prereq in expanded_prereqs {
        knowledge.push_str(&format!(
            "#### Expanded Related [{}] `{}`\nDesc: {}\n```\n{}\n```\n",
            prereq.primary.index_id,
            prereq.primary.symbol,
            prereq.primary.description,
            prereq.primary.code
        ));
    }
    if knowledge.is_empty() {
        knowledge.push_str("  (no matching repair shard hits)\n");
    }

    format!(
        "\
{guidance}{retry_strategy_section}{error_anchors_section}

Original goal: {goal}
Milestone `{id}`: {title}
Milestone details: {desc}
Language: {lang}
Permitted target_files: {targets}
Required local non-stub expected_symbols: {symbols}
Locked paths (FORBIDDEN): {locked}
Previously failed patch hashes count: {failed_count}

Structured diagnostics:
{err_json}

Verification stderr:
{stderr}

Full current target file contents on disk (preserve existing declarations and return complete files):
{full_files_section}
{slice_section}
Shard repair knowledge (error_tags + symbol + gotcha-boosted):
{knowledge}
Required output format (raw code, no JSON escaping):
<<<FILE: relative/path.ext>>>
<complete fixed file contents>
<<<END_FILE>>>",
        goal = workspace_spec.goal,
        id = milestone.id,
        title = milestone.title,
        desc = milestone.description,
        lang = workspace_spec.language,
        targets = milestone.target_files.join(", "),
        symbols = milestone.expected_symbols.join(", "),
        locked = workspace_spec.locked_paths.join(", "),
        failed_count = failed_hashes.len(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_python_rust_and_typescript_diagnostics_generically() {
        let py_stderr = r#"
Traceback (most recent call last):
  File "src/models.py", line 18, in serialize_user
    return user.dict()
AttributeError: 'User' object has no attribute 'dict'
"#;
        let py_errs = parse_stderr_errors(py_stderr, None);
        assert_eq!(py_errs.len(), 1);
        assert_eq!(py_errs[0].error_type, "AttributeError");
        assert_eq!(py_errs[0].file.as_deref(), Some("src/models.py"));
        assert_eq!(py_errs[0].line, Some(18));

        let rs_stderr = r#"
error[E0382]: borrow of moved value: `payload`
  --> src/handler.rs:24:13
"#;
        let rs_errs = parse_stderr_errors(rs_stderr, None);
        assert_eq!(rs_errs.len(), 1);
        assert_eq!(rs_errs[0].code.as_deref(), Some("E0382"));
        assert_eq!(rs_errs[0].file.as_deref(), Some("src/handler.rs"));
        assert_eq!(rs_errs[0].line, Some(24));
        assert_eq!(rs_errs[0].symbol.as_deref(), Some("payload"));

        let ts_stderr =
            "src/scene.ts(42,9): error TS2339: Property 'orbit' does not exist on type 'Camera'.";
        let ts_errs = parse_stderr_errors(ts_stderr, None);
        assert_eq!(ts_errs.len(), 1);
        assert_eq!(ts_errs[0].code.as_deref(), Some("TS2339"));
        assert_eq!(ts_errs[0].file.as_deref(), Some("src/scene.ts"));
        assert_eq!(ts_errs[0].line, Some(42));
        assert_eq!(ts_errs[0].symbol.as_deref(), Some("orbit"));
    }

    #[test]
    fn prefers_deepest_editable_workspace_frame_over_dependency_and_preserves_diagnostic_tags() {
        let root =
            std::env::temp_dir().join(format!("sisu-repair-frame-select-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("tests")).unwrap();
        std::fs::create_dir_all(root.join(".venv/lib/python3.12/site-packages/valpkg")).unwrap();
        std::fs::write(
            root.join("src/orders.py"),
            "def parse_order(p):\n    return p\n",
        )
        .unwrap();
        std::fs::write(root.join("tests/test_orders.py"), "def test_it(): pass\n").unwrap();

        let locked = vec!["tests/".to_owned(), ".sisu/".to_owned()];

        // Traceback with: locked test frame -> editable workspace frame -> external venv dependency frame.
        // Includes multi-line diagnostic codes (`missing`, `Field required`, `extra_forbidden`, `multiple_of`).
        let traceback = format!(
            r#"Traceback (most recent call last):
  File "{root}/tests/test_orders.py", line 12, in test_order_alias
    parse_order({{"order_id": 1}})
  File "{root}/src/orders.py", line 25, in parse_order
    return Order.model_validate(payload)
  File "{root}/.venv/lib/python3.12/site-packages/valpkg/main.py", line 596, in model_validate
    return cls.__validator__.validate_python(obj)
valpkg_core.ValidationError: 2 validation errors for Order
orderId
  Field required [type=missing, input_value={{'order_id': 1}}, input_type=dict]
    For further information visit https://errors.example.dev/2.14/v/missing
debug
  Extra inputs are not permitted [type=extra_forbidden, input_value=True, input_type=bool]
"#,
            root = root.display()
        );

        let errs = parse_stderr_errors_in_workspace(
            &traceback,
            Some(&root),
            &locked,
            Some("src/fallback.py"),
        );
        assert_eq!(errs.len(), 1);
        let err = &errs[0];
        // Deepest EDITABLE workspace frame chosen (neither `.venv/.../site-packages/...` nor locked `tests/`).
        assert_eq!(err.file.as_deref(), Some("src/orders.py"));
        assert_eq!(err.line, Some(25));
        // External exception type and specific diagnostic codes/phrases preserved!
        assert_eq!(err.error_type, "ValidationError");
        assert_eq!(err.code.as_deref(), Some("missing"));
        assert!(err.detail_tokens.iter().any(|t| t == "missing"));
        assert!(err.detail_tokens.iter().any(|t| t == "Field required"));
        assert!(err.detail_tokens.iter().any(|t| t == "extra_forbidden"));
        assert!(err.detail_tokens.iter().any(|t| t == "orderId"));
        assert!(err.detail_tokens.iter().any(|t| t == "parse_order"));

        let query = build_repair_query(&errs, None, EscalationLevel::LocalSlice);
        assert!(query.contains("ValidationError"));
        assert!(query.contains("missing"));
        assert!(query.contains("Field required"));
        assert!(query.contains("extra_forbidden"));
        assert!(query.contains("orderId"));

        // Verify repair_lookup ranks the exact diagnostic snippet #1 when generic ValidationError
        // is shared across multiple snippets.
        let mut engine = SisuSearchEngine::open_in_memory().unwrap();
        let pack = r#"
{"index_id":"valpkg:1.0:generic_gt:01","pack_id":"python_valpkg_1_0","language":"python","framework":"valpkg","version":"1.0","kind":"recipe","topic":"constraints","symbol":"limit","description":"Positive limit constraint.","helper":"Use gt=0 on limit.","code":"limit: int = Field(gt=0)","error_tags":["ValidationError","greater_than"],"related_ids":[]}
{"index_id":"valpkg:1.0:alias_missing_gotcha:01","pack_id":"python_valpkg_1_0","language":"python","framework":"valpkg","version":"1.0","kind":"gotcha","topic":"config","symbol":"validate_by_name","description":"Guessed config key leaves aliased field raising Field required missing error.","helper":"Enable validate_by_name=True.","code":"model_config = ConfigDict(validate_by_name=True)","error_tags":["ValidationError","missing","Field required"],"related_ids":[]}
{"index_id":"valpkg:1.0:both_false_gotcha:01","pack_id":"python_valpkg_1_0","language":"python","framework":"valpkg","version":"1.0","kind":"gotcha","topic":"config","symbol":"validate_by_alias","description":"Setting both flags False raises ConfigUserError.","helper":"Keep at least one flag enabled.","code":"model_config = ConfigDict(validate_by_alias=False, validate_by_name=True)","error_tags":["ConfigUserError","validate-by-alias-and-name-false"],"related_ids":[]}
"#;
        engine.ingest_jsonl_str(pack, Some("valpkg.jsonl")).unwrap();

        let repair_hits = engine
            .repair_lookup(&query, &SearchFilter::for_pack("python_valpkg_1_0"), 3)
            .unwrap();
        assert_eq!(
            repair_hits.hits[0].index_id,
            "valpkg:1.0:alias_missing_gotcha:01"
        );

        // Also test slugged URL error code (`validate-by-alias-and-name-false`) after a blank line.
        let user_err_tb = format!(
            r#"Traceback (most recent call last):
  File "{root}/src/orders.py", line 9, in build_model
    class BadOrder(BaseRecord):
  File "{root}/.venv/lib/python3.12/site-packages/valpkg/_internal/meta.py", line 180, in __new__
    complete_model()
valpkg.errors.ConfigUserError: At least one of `validate_by_alias` or `validate_by_name` must be set to True.

For further information visit https://errors.example.dev/2.14/u/validate-by-alias-and-name-false
"#,
            root = root.display()
        );
        let user_errs = parse_stderr_errors_in_workspace(&user_err_tb, Some(&root), &locked, None);
        assert_eq!(user_errs.len(), 1);
        assert_eq!(user_errs[0].file.as_deref(), Some("src/orders.py"));
        assert_eq!(user_errs[0].line, Some(9));
        assert_eq!(
            user_errs[0].code.as_deref(),
            Some("validate-by-alias-and-name-false")
        );
        let slug_query = build_repair_query(&user_errs, None, EscalationLevel::LocalSlice);
        assert!(slug_query.contains("validate-by-alias-and-name-false"));
        let slug_hits = engine
            .repair_lookup(&slug_query, &SearchFilter::for_pack("python_valpkg_1_0"), 3)
            .unwrap();
        assert_eq!(
            slug_hits.hits[0].index_id,
            "valpkg:1.0:both_false_gotcha:01"
        );

        // Also verify JS/TS `at ...` stack trace picks editable workspace frame over `node_modules/`.
        let node_tb = format!(
            "TypeError: Cannot read properties of undefined (reading 'orbit')\n    at validate ({root}/node_modules/lib/index.js:88:12)\n    at updateCamera ({root}/src/scene.ts:42:9)\n",
            root = root.display()
        );
        std::fs::write(
            root.join("src/scene.ts"),
            "export function updateCamera() {}\n",
        )
        .unwrap();
        let node_errs = parse_stderr_errors_in_workspace(&node_tb, Some(&root), &locked, None);
        assert_eq!(node_errs.len(), 1);
        assert_eq!(node_errs[0].file.as_deref(), Some("src/scene.ts"));
        assert_eq!(node_errs[0].line, Some(42));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn repair_prompt_includes_full_file_and_goal_and_strips_internal_checker_tokens() {
        let full_source = concat!(
            "from demo_lib import BaseRecord, ConfigDict, Field\n",
            "\n",
            "\n",
            "class Customer(BaseRecord):\n",
            "    model_config = ConfigDict(validate_by_name=True, validate_by_alias=True)\n",
            "    customer_id: int = Field(alias=\"customerId\")\n",
            "\n",
            "\n",
            "def format_customer_tag(c: Customer) -> str:\n",
            "    return f\"cust-{c.customer_id}\"\n",
        );

        let ws = WorkspaceSpec {
            goal: "Fix Customer alias validation in src/customer.py while keeping format_customer_tag intact."
                .to_owned(),
            language: crate::sisu_specs::Language::Python,
            framework: Some("demo_lib".to_owned()),
            framework_version: Some("1.0".to_owned()),
            shard_id: Some("python_demo_lib_1_0".to_owned()),
            active_shard_ids: vec!["python_demo_lib_1_0".to_owned()],
            mode: crate::sisu_specs::ExecutionMode::Build,
            model_source: "local:ollama".to_owned(),
            model_name: "qwen2.5-coder:7b".to_owned(),
            verify_cmd: "pytest -q".to_owned(),
            verify_cmds: vec!["pytest -q".to_owned()],
            locked_paths: vec!["tests/".to_owned(), ".sisu/".to_owned()],
        };
        let milestone = PlannedMilestone {
            id: "m1".to_owned(),
            title: "Fix Customer config".to_owned(),
            description: "Enable field name and wire alias validation on Customer.".to_owned(),
            target_files: vec!["src/customer.py".to_owned()],
            expected_symbols: vec!["Customer".to_owned()],
            shard_index_ids: vec![],
        };
        // Deliberately simulate a narrow line-1 AST slice (just the import line, like Scenario B!).
        let line1_slice = extract_repair_context(
            Path::new("src/customer.py"),
            full_source,
            1,
            EscalationLevel::LocalSlice,
            600,
        );
        let full_targets = vec![("src/customer.py".to_owned(), full_source.to_owned())];
        let prompt = build_repair_prompt(
            &ws,
            &milestone,
            1,
            3,
            EscalationLevel::LocalSlice,
            &[],
            "AssertionError: validation mismatch",
            &full_targets,
            Some(&line1_slice),
            &[],
            &[],
            &[],
        );

        // Must compose shared prompts guidance, original goal, FULL file content, AND focused AST slice.
        assert!(prompt.contains("Mode: REPAIR"));
        assert!(prompt.contains("Fix Customer alias validation in src/customer.py"));
        assert!(prompt.contains("class Customer(BaseRecord):"));
        assert!(prompt.contains("def format_customer_tag(c: Customer) -> str:"));
        assert!(prompt.contains("Highlighted AST focus region"));
        assert!(prompt.contains("from demo_lib import BaseRecord, ConfigDict, Field"));

        // Internal checker enum/boilerplate names MUST be stripped from `repair_lookup` queries so
        // `StubOrMissingSymbol` cannot false-match domain keywords like `MISSING`.
        let checker_errs = vec![
            StructuredError {
                error_type: "StubOrMissingSymbol".to_owned(),
                code: None,
                file: Some("src/customer.py".to_owned()),
                line: Some(1),
                symbol: Some("ConfigDict".to_owned()),
                message: "symbol 'ConfigDict' failed AST verification in [src/customer.py]: symbol declaration not found in target_files".to_owned(),
                detail_tokens: vec!["symbol declaration not found in target_files".to_owned()],
            },
            StructuredError {
                error_type: "VerificationError".to_owned(),
                code: None,
                file: None,
                line: None,
                symbol: None,
                message: "no workspace changes detected in shadow.git".to_owned(),
                detail_tokens: vec![],
            },
        ];

        let query = build_repair_query(&checker_errs, Some(&line1_slice), EscalationLevel::LocalSlice);
        assert!(!query.contains("StubOrMissingSymbol"));
        assert!(!query.contains("VerificationError"));
        assert!(!query.contains("symbol declaration not found"));
        assert!(query.contains("ConfigDict"));

        // Verify `repair_lookup` with that query does NOT false-match a `MISSING` sentinel record,
        // and that generic `ImportError` does NOT promote an unrelated snippet over a targeted match.
        let mut engine = SisuSearchEngine::open_in_memory().unwrap();
        let pack = r#"
{"index_id":"demo:1.0:missing_sentinel:01","pack_id":"python_demo_1_0","language":"python","framework":"demo","version":"1.0","kind":"symbol","topic":"sentinel","symbol":"MISSING","description":"Sentinel distinguishing omitted fields from None.","helper":"Import MISSING sentinel.","code":"from demo import MISSING","error_tags":["MISSING"],"related_ids":[]}
{"index_id":"demo:1.0:config_dict_alias:01","pack_id":"python_demo_1_0","language":"python","framework":"demo","version":"1.0","kind":"gotcha","topic":"config","symbol":"ConfigDict","description":"Configure alias and field name validation with ConfigDict.","helper":"Use ConfigDict(validate_by_name=True, validate_by_alias=True).","code":"model_config = ConfigDict(validate_by_name=True, validate_by_alias=True)","error_tags":["ConfigError","missing"],"related_ids":[]}
{"index_id":"demo:1.0:unrelated_import:01","pack_id":"python_demo_1_0","language":"python","framework":"demo","version":"1.0","kind":"gotcha","topic":"email","symbol":"EmailType","description":"EmailType requires an optional dependency package.","helper":"Install email extra.","code":"from demo import EmailType","error_tags":["ImportError"],"related_ids":[]}
"#;
        engine.ingest_jsonl_str(pack, Some("demo.jsonl")).unwrap();

        let hits = engine
            .repair_lookup(&query, &SearchFilter::for_pack("python_demo_1_0"), 3)
            .unwrap();
        assert!(!hits.hits.is_empty());
        assert_eq!(hits.hits[0].index_id, "demo:1.0:config_dict_alias:01");
        assert_ne!(hits.hits[0].index_id, "demo:1.0:missing_sentinel:01");

        // Generic ImportError paired with ConfigDict must NOT rank EmailType ahead of ConfigDict.
        let import_err_query = "ImportError ConfigDict validate_by_name";
        let import_hits = engine
            .repair_lookup(import_err_query, &SearchFilter::for_pack("python_demo_1_0"), 3)
            .unwrap();
        assert_eq!(import_hits.hits[0].index_id, "demo:1.0:config_dict_alias:01");
    }

    #[test]
    fn repair_retry_prompt_includes_prior_failures_failed_hashes_and_strategy_shift_guidance() {
        let ws = WorkspaceSpec {
            goal: "Ensure Service.summary() returns a dict cleanly.".to_owned(),
            language: crate::sisu_specs::Language::Python,
            framework: None,
            framework_version: None,
            shard_id: None,
            active_shard_ids: Vec::new(),
            mode: crate::sisu_specs::ExecutionMode::Build,
            model_source: "local:ollama".to_owned(),
            model_name: "qwen2.5-coder:7b".to_owned(),
            verify_cmd: "pytest -q".to_owned(),
            verify_cmds: vec!["pytest -q".to_owned()],
            locked_paths: vec!["tests/".to_owned(), ".sisu/".to_owned()],
        };
        let milestone = PlannedMilestone {
            id: "m1".to_owned(),
            title: "Fix Service.summary".to_owned(),
            description: "Implement callable summary() on Service.".to_owned(),
            target_files: vec!["src/service.py".to_owned()],
            expected_symbols: vec!["Service".to_owned(), "Service.summary".to_owned()],
            shard_index_ids: vec![],
        };
        let hash1 = "1111222233334444555566667777888899990000aaaabbbbccccddddeeeeffff".to_owned();
        let prior_attempts = vec![
            RepairAttemptRecord {
                attempt: 1,
                escalation_level: EscalationLevel::LocalSlice,
                parsed_errors: vec![],
                ast_slice: None,
                repair_query: "TypeError summary".to_owned(),
                repair_hits_count: 0,
                related_prereqs_count: 0,
                repair_log_ids: vec![],
                parse_ok: true,
                parse_error: None,
                path_check_ok: true,
                patch_hash: Some(hash1.clone()),
                skipped_duplicate: false,
                syntax_precheck_failed: false,
                verifier_exit_codes: vec![1],
                gate_failure_reasons: vec![
                    "verify command 'pytest -q' failed (exit 1): TypeError: 'dict' object is not callable"
                        .to_owned(),
                ],
                checker_passed: false,
            },
            RepairAttemptRecord {
                attempt: 2,
                escalation_level: EscalationLevel::EnclosingScope,
                parsed_errors: vec![],
                ast_slice: None,
                repair_query: "TypeError summary".to_owned(),
                repair_hits_count: 0,
                related_prereqs_count: 0,
                repair_log_ids: vec![],
                parse_ok: true,
                parse_error: None,
                path_check_ok: true,
                patch_hash: Some(hash1.clone()),
                skipped_duplicate: true,
                syntax_precheck_failed: false,
                verifier_exit_codes: vec![],
                gate_failure_reasons: vec![format!(
                    "Duplicate patch hash {hash1} was already tried and failed; generate a distinct fix."
                )],
                checker_passed: false,
            },
        ];

        let prompt = build_repair_prompt_with_history(
            &ws,
            &milestone,
            3,
            3,
            EscalationLevel::ParentContainer,
            &[],
            "TypeError: 'dict' object is not callable",
            &[(
                "src/service.py".to_owned(),
                "class Service:\n    @property\n    def summary(self):\n        return {}\n"
                    .to_owned(),
            )],
            None,
            &[],
            &[],
            std::slice::from_ref(&hash1),
            &prior_attempts,
            true,
        );

        assert!(prompt.contains("ANTI-REPEAT & STRATEGY-SHIFT GUIDANCE:"));
        assert!(prompt.contains("DUPLICATE REJECTED"));
        assert!(prompt.contains("SAME ERROR REPEATED"));
        assert!(prompt.contains("non-callable descriptors, properties"));
        assert!(prompt.contains(&hash1));
        assert!(prompt.contains("Attempt 1 [CHECKER hash 111122223333]"));
        assert!(prompt.contains("TypeError: 'dict' object is not callable"));
        assert!(prompt.contains("Attempt 2 [DUPLICATE hash 111122223333]"));
    }

    #[test]
    fn extracts_concrete_error_anchors_across_languages_and_includes_them_in_repair_prompt() {
        // 1. Python TypeError with failing assertion context line (`Service(7).summary()`).
        let py_stderr = concat!(
            "Traceback (most recent call last):\n",
            "  File \"tests/test_svc.py\", line 4, in <module>\n",
            "    assert Service(7).summary() == {'value': 7}\n",
            "TypeError: 'dict' object is not callable\n",
        );
        let py_errs = parse_stderr_errors(py_stderr, Some("src/svc.py"));
        let py_anchors = extract_error_anchors(&py_errs, py_stderr);
        assert_eq!(py_anchors.len(), 1);
        assert_eq!(py_anchors[0].error_type, "TypeError");
        assert!(py_anchors[0].message.contains("'dict' object is not callable"));
        assert!(py_anchors[0].referenced_symbols.iter().any(|s| s == "Service"));
        assert!(py_anchors[0].referenced_symbols.iter().any(|s| s == "summary"));

        // 2. Rust compile diagnostic (`error[E0599]`).
        let rust_stderr = concat!(
            "error[E0599]: no method named `to_dict` found for struct `RecordBox` in the current scope\n",
            "  --> src/lib.rs:14:18\n",
            "   |\n",
            "14 |     record_box.to_dict()\n",
        );
        let rust_errs = parse_stderr_errors(rust_stderr, None);
        let rust_anchors = extract_error_anchors(&rust_errs, rust_stderr);
        assert_eq!(rust_anchors.len(), 1);
        assert_eq!(rust_anchors[0].code.as_deref(), Some("E0599"));
        assert_eq!(rust_anchors[0].file.as_deref(), Some("src/lib.rs"));
        assert_eq!(rust_anchors[0].line, Some(14));
        assert!(rust_anchors[0].referenced_symbols.iter().any(|s| s == "to_dict"));
        assert!(rust_anchors[0].referenced_symbols.iter().any(|s| s == "RecordBox"));

        // 3. TypeScript diagnostic (`TS2339`).
        let ts_stderr =
            "src/scene.ts(42,9): error TS2339: Property 'orbitRadius' does not exist on type 'CameraRig'.\n";
        let ts_errs = parse_stderr_errors(ts_stderr, None);
        let ts_anchors = extract_error_anchors(&ts_errs, ts_stderr);
        assert_eq!(ts_anchors.len(), 1);
        assert_eq!(ts_anchors[0].code.as_deref(), Some("TS2339"));
        assert_eq!(ts_anchors[0].file.as_deref(), Some("src/scene.ts"));
        assert_eq!(ts_anchors[0].line, Some(42));
        assert!(ts_anchors[0].referenced_symbols.iter().any(|s| s == "orbitRadius"));
        assert!(ts_anchors[0].referenced_symbols.iter().any(|s| s == "CameraRig"));

        // 4. Fallback anchor when no structured parser matched raw tool stderr.
        let raw_stderr = "check failed: missing export `compute_interval` in target\n";
        let fallback_anchors = extract_error_anchors(&[], raw_stderr);
        assert_eq!(fallback_anchors.len(), 1);
        assert!(fallback_anchors[0].message.contains("compute_interval"));
        assert!(fallback_anchors[0]
            .referenced_symbols
            .iter()
            .any(|s| s == "compute_interval"));

        // 5. Verify `build_repair_prompt` surfaces the targeted anchors prominently.
        let ws = WorkspaceSpec {
            goal: "Fix Service.summary()".to_owned(),
            language: crate::sisu_specs::Language::Python,
            framework: None,
            framework_version: None,
            shard_id: None,
            active_shard_ids: Vec::new(),
            mode: crate::sisu_specs::ExecutionMode::Build,
            model_source: "local:ollama".to_owned(),
            model_name: "qwen2.5-coder:7b".to_owned(),
            verify_cmd: "pytest -q".to_owned(),
            verify_cmds: vec!["pytest -q".to_owned()],
            locked_paths: vec!["tests/".to_owned(), ".sisu/".to_owned()],
        };
        let milestone = PlannedMilestone {
            id: "m1".to_owned(),
            title: "Fix Service".to_owned(),
            description: "Ensure summary() is callable".to_owned(),
            target_files: vec!["src/svc.py".to_owned()],
            expected_symbols: vec!["Service".to_owned(), "Service.summary".to_owned()],
            shard_index_ids: vec![],
        };
        let prompt = build_repair_prompt(
            &ws,
            &milestone,
            1,
            3,
            EscalationLevel::LocalSlice,
            &py_errs,
            py_stderr,
            &[("src/svc.py".to_owned(), "class Service:\n    pass\n".to_owned())],
            None,
            &[],
            &[],
            &[],
        );
        assert!(prompt.contains("TARGETED FAILURE ANCHORS (FIX THESE DIRECTLY):"));
        assert!(prompt.contains("TypeError"));
        assert!(prompt.contains("'dict' object is not callable"));
        assert!(prompt.contains("Service"));
        assert!(prompt.contains("summary"));
    }
}
