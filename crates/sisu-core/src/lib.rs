//! `sisu-core`: Sisu's model-agnostic, deterministic code repair and execution engine.
//!
//! Pipeline stages wired into [`SisuEngine`]:
//! `state` -> `runner` -> `knowledge` -> `packer` -> `agent` -> `patcher` -> `runner`.

pub mod agent;
mod build;
pub mod knowledge;
pub mod languages;
pub mod models;
pub mod packer;
pub mod patcher;
pub mod repair;
pub mod runner;
pub mod state;
pub mod workspace;

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::mpsc::UnboundedSender;

pub use agent::prompts::{EXECUTOR_SYSTEM_PROMPT, PROJECT_SYSTEM_PROMPT, REPAIR_SYSTEM_PROMPT};
pub use agent::{
    AgentConfig, AgentEvent, LlmError, LlmResponse, LlmRuntime, MilestonePrompt, ModelConfig,
    RepairPrompt, RigRuntime, TokenUsage,
};
pub use build::{
    BuildError, BuildEvent, BuildOptions, BuildReport, resolve_build_check, resolve_plan_check,
};
pub use knowledge::{
    CodeContext, ExtractedKnowledge, KnowledgeError, KnowledgeExtractor, SnifferPaths,
    SymbolKnowledge,
};
pub use models::{
    FilePatch, FileWrite, GeneratedPayload, Milestone, ProjectPlan, RepairPayload, TaskStatus,
};
pub use packer::{
    AttemptSummary, KnowledgeEntry, PackerInput, PacketBudget, PacketBuilder, RepairPacket,
    SectionTokens, estimate_tokens,
};
pub use patcher::{AppliedPatch, SafePatchError, SafePatcher};
pub use runner::{
    CheckResult, CheckpointOutcome, CommandRunner, DependencyInstallResult, DependencyInstaller,
    Diagnostic, DiagnosticLanguage, GitCheckpoint, MissingPackage, PackageEcosystem, RunnerError,
};
pub use state::{
    ActiveMilestone, AgentsRules, AttemptLog, AttemptLogStore, AttemptOutcome, InitReport,
    LoopStatus, PlanError, SisuConfig, StateError, WorkspaceState, compute_error_hash,
    init_workspace, load_plan, parse_project_plan, persist_plan, validate_project_plan,
};

/// Top-level errors returned by [`SisuEngine`].
#[derive(Debug, Error)]
pub enum EngineError {
    #[error("Workspace state error: {0}")]
    State(#[from] StateError),
    #[error("Command runner error: {0}")]
    Runner(#[from] RunnerError),
    #[error("Knowledge extraction error: {0}")]
    Knowledge(#[from] KnowledgeError),
    #[error("LLM runtime error: {0}")]
    Agent(#[from] LlmError),
    #[error("Could not record repair progress: {0}")]
    Progress(String),
    #[error("No check command configured in .sisu/config.toml and none could be auto-detected")]
    NoCheckCommand,
}

/// Terminal outcome of a [`SisuEngine::repair_workspace`] run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RepairStatus {
    /// Initial check command already exited 0; no repair was necessary.
    AlreadyPassing,
    /// Repair loop resolved all failures and the check command exited 0.
    Resolved,
    /// Aborted because an identical error hash repeated at least `max_identical_errors` times.
    LoopDetected {
        error_hash: String,
        identical_count: usize,
    },
    /// Reached `max_repair_attempts` without the check command passing.
    MaxAttemptsExceeded,
    /// Check command failed, but no repairable source location could be identified.
    UnparseableFailure,
}

/// Complete audit trail of a deterministic repair pipeline execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepairReport {
    pub status: RepairStatus,
    pub command: String,
    pub attempts_run: usize,
    pub milestone: Option<ActiveMilestone>,
    pub checkpoint: Option<CheckpointOutcome>,
    pub installed_dependencies: Vec<DependencyInstallResult>,
    pub applied_patches: Vec<AppliedPatch>,
    pub packets: Vec<RepairPacket>,
    pub final_check: CheckResult,
}

/// Read-only progress emitted by [`SisuEngine::repair_workspace_observed`].
#[derive(Debug)]
pub enum RepairEvent<'a> {
    /// About to run the workspace check command.
    Checking,
    /// Beginning a repair attempt.
    Attempt { number: usize, limit: usize },
    /// About to extract context for the selected diagnostic.
    Slicing(&'a Diagnostic),
    /// Context extracted for the selected diagnostic.
    Slice(&'a CodeContext),
    /// Prepared prompt components before calling the configured runtime.
    Prompt {
        static_prefix: &'a str,
        dynamic_packet: &'a str,
    },
    /// An agent-supplied patch awaiting validation and application.
    PatchProposed(&'a FilePatch),
}

pub(crate) enum BuildRepairEvent<'a> {
    Progress(RepairEvent<'a>),
    Checked(&'a CheckResult),
    FileProposed {
        file: &'a Path,
        original: &'a str,
        replacement: &'a str,
    },
    FilesApplied(&'a [AppliedPatch]),
}

struct CheckedRepair<'a> {
    workspace: &'a Path,
    state: &'a WorkspaceState,
    runner: &'a CommandRunner,
    direct_goal: Option<&'a str>,
    max_attempts: usize,
    checkpoint: Option<CheckpointOutcome>,
    allow_dependency_install: bool,
}

/// Orchestrates the complete v1 deterministic repair pipeline:
/// `state -> runner -> knowledge -> packer -> agent -> patcher -> runner`.
pub struct SisuEngine {
    runtime: Arc<dyn LlmRuntime>,
    runner: CommandRunner,
    knowledge: KnowledgeExtractor,
    patcher: SafePatcher,
}

impl SisuEngine {
    /// Creates a new engine wired to any [`LlmRuntime`] implementation (e.g. [`RigRuntime`] or test stub).
    pub fn new(runtime: Arc<dyn LlmRuntime>) -> Self {
        Self {
            runtime,
            runner: CommandRunner::default(),
            knowledge: KnowledgeExtractor::new(),
            patcher: SafePatcher::new(),
        }
    }

    /// Creates an engine backed by the existing [`RigRuntime`] targeting local Ollama
    /// (for example `"ollama/qwen2.5-coder:7b"`).
    pub fn with_ollama(
        model_ref: impl Into<String>,
        tx: Option<UnboundedSender<AgentEvent>>,
    ) -> Result<Self, LlmError> {
        let model_ref = model_ref.into();
        let mut coder = ModelConfig::for_coder(model_ref.clone());
        coder.context_window = Some(8192);
        coder.timeout_secs = 180;
        let mut planner = ModelConfig::for_planner(model_ref);
        planner.context_window = Some(8192);
        planner.timeout_secs = 180;

        let runtime = RigRuntime::new(AgentConfig { planner, coder }, tx)?;
        Ok(Self::new(Arc::new(runtime)))
    }

    /// Replaces the default [`CommandRunner`] (useful for custom timeouts, PATH, or offline test shims).
    pub fn with_runner(mut self, runner: CommandRunner) -> Self {
        self.runner = runner;
        self
    }

    /// Replaces the default [`KnowledgeExtractor`] (useful for custom local registry/venv search paths).
    pub fn with_knowledge(mut self, knowledge: KnowledgeExtractor) -> Self {
        self.knowledge = knowledge;
        self
    }

    /// Runs the check command once without modifying any files (powers `sisu check`).
    pub async fn check_workspace(
        &self,
        workspace: impl AsRef<Path>,
        command_override: Option<&str>,
    ) -> Result<CheckResult, EngineError> {
        let workspace = workspace.as_ref();
        let state = WorkspaceState::load(workspace)?;
        let command = command_override
            .map(str::to_string)
            .or_else(|| state.config.resolve_check_command(workspace))
            .ok_or(EngineError::NoCheckCommand)?;

        let mut runner = self.runner.clone();
        runner.timeout = std::time::Duration::from_secs(state.config.command_timeout_secs);
        Ok(runner.run_check(workspace, &command).await?)
    }

    /// Runs the full deterministic repair pipeline on `workspace`:
    /// `state -> runner -> knowledge -> packer -> agent -> patcher -> runner`.
    pub async fn repair_workspace(
        &self,
        workspace: impl AsRef<Path>,
        command_override: Option<&str>,
        max_attempts_override: Option<usize>,
    ) -> Result<RepairReport, EngineError> {
        self.repair_workspace_observed(workspace, command_override, max_attempts_override, |_| {})
            .await
    }

    /// Runs the repair pipeline and reports progress to a synchronous observer.
    pub async fn repair_workspace_observed(
        &self,
        workspace: impl AsRef<Path>,
        command_override: Option<&str>,
        max_attempts_override: Option<usize>,
        observe: impl FnMut(RepairEvent<'_>) + Send,
    ) -> Result<RepairReport, EngineError> {
        self.repair_workspace_with_scope(
            workspace.as_ref(),
            command_override,
            max_attempts_override,
            None,
            observe,
        )
        .await
    }

    /// Repairs a workspace check failure directly, optionally guided by a user goal.
    /// A blank goal still uses direct repair and skips the workspace's active milestone.
    pub async fn repair_workspace_with_goal_observed(
        &self,
        workspace: impl AsRef<Path>,
        command_override: Option<&str>,
        max_attempts_override: Option<usize>,
        goal: &str,
        observe: impl FnMut(RepairEvent<'_>) + Send,
    ) -> Result<RepairReport, EngineError> {
        self.repair_workspace_with_scope(
            workspace.as_ref(),
            command_override,
            max_attempts_override,
            Some(goal),
            observe,
        )
        .await
    }

    async fn repair_workspace_with_scope(
        &self,
        workspace: &Path,
        command_override: Option<&str>,
        max_attempts_override: Option<usize>,
        direct_goal: Option<&str>,
        mut observe: impl FnMut(RepairEvent<'_>) + Send,
    ) -> Result<RepairReport, EngineError> {
        let _lock = runner::WorkspaceLock::acquire(workspace)?;
        let state = WorkspaceState::load_with_milestone(workspace, direct_goal.is_none())?;
        let command = command_override
            .map(str::to_string)
            .or_else(|| state.config.resolve_check_command(workspace))
            .ok_or(EngineError::NoCheckCommand)?;

        let max_attempts = max_attempts_override
            .unwrap_or(state.config.max_repair_attempts)
            .max(1);

        let mut runner = self.runner.clone();
        runner.timeout = std::time::Duration::from_secs(state.config.command_timeout_secs);

        // Step 1: Initial verification check.
        observe(RepairEvent::Checking);
        let current_check = runner.run_check(workspace, &command).await?;
        if current_check.success {
            return Ok(RepairReport {
                status: RepairStatus::AlreadyPassing,
                command,
                attempts_run: 0,
                milestone: state.active_milestone,
                checkpoint: None,
                installed_dependencies: Vec::new(),
                applied_patches: Vec::new(),
                packets: Vec::new(),
                final_check: current_check,
            });
        }

        // Step 2: Create a non-destructive Git checkpoint before any edit or dependency install.
        let checkpoint = if state.config.create_git_checkpoints {
            let label = state
                .active_milestone
                .as_ref()
                .and_then(|m| m.id.as_deref())
                .unwrap_or("repair");
            Some(runner.checkpoint(workspace, label)?)
        } else {
            None
        };

        self.repair_checked(
            CheckedRepair {
                workspace,
                state: &state,
                runner: &runner,
                direct_goal,
                max_attempts,
                checkpoint,
                allow_dependency_install: state.config.allow_dependency_install,
            },
            current_check,
            |event| {
                if let BuildRepairEvent::Progress(event) = event {
                    observe(event);
                }
                Ok(())
            },
        )
        .await
    }

    /// Repairs a failed Build check using its already locked workspace and prepared environment.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn repair_after_build(
        &self,
        workspace: &Path,
        state: &WorkspaceState,
        runner: &CommandRunner,
        current_check: CheckResult,
        goal: &str,
        max_attempts: usize,
        observe: impl FnMut(BuildRepairEvent<'_>) -> Result<(), String> + Send,
    ) -> Result<RepairReport, EngineError> {
        self.repair_checked(
            CheckedRepair {
                workspace,
                state,
                runner,
                direct_goal: Some(goal),
                max_attempts,
                checkpoint: None,
                // Build already set up the workspace via its language adapter, which tracks
                // manifest changes and persists dependencies for the next run.
                allow_dependency_install: false,
            },
            current_check,
            observe,
        )
        .await
    }

    async fn repair_checked(
        &self,
        repair: CheckedRepair<'_>,
        mut current_check: CheckResult,
        mut observe: impl FnMut(BuildRepairEvent<'_>) -> Result<(), String> + Send,
    ) -> Result<RepairReport, EngineError> {
        let CheckedRepair {
            workspace,
            state,
            runner,
            direct_goal,
            max_attempts,
            checkpoint,
            allow_dependency_install,
        } = repair;
        let command = current_check.command.clone();
        let milestone = state
            .active_milestone
            .as_ref()
            .filter(|_| direct_goal.is_none());
        let milestone_label = milestone.map(ActiveMilestone::render_concise);
        let mut installed_dependencies: Vec<DependencyInstallResult> = Vec::new();
        let mut installed_pkg_keys: HashSet<(PackageEcosystem, String)> = HashSet::new();
        let mut applied_patches: Vec<AppliedPatch> = Vec::new();
        let mut packets: Vec<RepairPacket> = Vec::new();
        let mut attempts_run = 0usize;

        let packet_builder =
            PacketBuilder::new(PacketBudget::with_max_tokens(state.config.token_budget));

        for attempt in 1..=max_attempts {
            attempts_run = attempt;
            observe(BuildRepairEvent::Progress(RepairEvent::Attempt {
                number: attempt,
                limit: max_attempts,
            }))
            .map_err(EngineError::Progress)?;

            // Step 3a: Handle missing-package diagnostics via allowlisted dependency installation.
            if allow_dependency_install && !current_check.missing_packages.is_empty() {
                let mut installed_any = false;
                for missing in &current_check.missing_packages {
                    let key = (missing.ecosystem, missing.package_name.clone());
                    if installed_pkg_keys.contains(&key) {
                        continue;
                    }
                    match runner
                        .install_dependency(workspace, missing.ecosystem, &missing.package_name)
                        .await
                    {
                        Ok(res) => {
                            let ok = res.success;
                            installed_pkg_keys.insert(key);
                            installed_dependencies.push(res.clone());
                            let _ = state.logs.append(&AttemptLog {
                                timestamp_ms: state::now_ms(),
                                attempt,
                                milestone: milestone_label.clone(),
                                command: command.clone(),
                                file: current_check
                                    .diagnostics
                                    .first()
                                    .map(|d| d.file.display().to_string()),
                                line: current_check.diagnostics.first().map(|d| d.line),
                                error_code: current_check
                                    .diagnostics
                                    .first()
                                    .and_then(|d| d.code.clone()),
                                error_message: format!(
                                    "Missing package `{}` ({:?})",
                                    missing.package_name, missing.ecosystem
                                ),
                                error_hash: compute_error_hash(
                                    None,
                                    None,
                                    Some("MISSING_PKG"),
                                    &missing.package_name,
                                ),
                                patch_summary: Some(format!(
                                    "ran `{}` (success={ok})",
                                    res.command_display
                                )),
                                added_dependencies: vec![missing.package_name.clone()],
                                outcome: if ok {
                                    AttemptOutcome::DependencyInstalled
                                } else {
                                    AttemptOutcome::VerificationFailed
                                },
                            });
                            if ok {
                                installed_any = true;
                            }
                        }
                        Err(err) => {
                            let _ = state.logs.append(&AttemptLog {
                                timestamp_ms: state::now_ms(),
                                attempt,
                                milestone: milestone_label.clone(),
                                command: command.clone(),
                                file: None,
                                line: None,
                                error_code: Some("DEP_REJECTED".into()),
                                error_message: err.to_string(),
                                error_hash: compute_error_hash(
                                    None,
                                    None,
                                    Some("DEP_REJECTED"),
                                    &missing.package_name,
                                ),
                                patch_summary: None,
                                added_dependencies: Vec::new(),
                                outcome: AttemptOutcome::PatchRejected,
                            });
                        }
                    }
                }

                if installed_any {
                    current_check =
                        run_repair_check(workspace, runner, &command, &mut observe).await?;
                    if current_check.success {
                        state.logs.append(&AttemptLog {
                            timestamp_ms: state::now_ms(),
                            attempt,
                            milestone: milestone_label.clone(),
                            command: command.clone(),
                            file: None,
                            line: None,
                            error_code: None,
                            error_message: "Check passed after dependency installation".into(),
                            error_hash: String::new(),
                            patch_summary: Some("installed missing dependencies".into()),
                            added_dependencies: installed_dependencies
                                .iter()
                                .map(|d| d.package_name.clone())
                                .collect(),
                            outcome: AttemptOutcome::Resolved,
                        })?;
                        return Ok(RepairReport {
                            status: RepairStatus::Resolved,
                            command,
                            attempts_run,
                            milestone: milestone.cloned(),
                            checkpoint,
                            installed_dependencies,
                            applied_patches,
                            packets,
                            final_check: current_check,
                        });
                    }
                    // Fall through to repair any remaining code/import error immediately using
                    // the newly installed package now visible to the sniffer.
                }
            }

            // Step 3b: Select primary diagnostic.
            let Some(diagnostic) = current_check.diagnostics.first().cloned() else {
                return Ok(RepairReport {
                    status: RepairStatus::UnparseableFailure,
                    command,
                    attempts_run,
                    milestone: milestone.cloned(),
                    checkpoint,
                    installed_dependencies,
                    applied_patches,
                    packets,
                    final_check: current_check,
                });
            };

            let file_str = diagnostic.file.display().to_string();
            let error_hash = compute_error_hash(
                Some(&file_str),
                Some(diagnostic.line),
                diagnostic.code.as_deref(),
                &diagnostic.message,
            );

            // Step 3c: Loop prevention check BEFORE calling the LLM.
            if let LoopStatus::LoopDetected {
                error_hash: hash,
                identical_count,
                ..
            } = state
                .logs
                .detect_loop(&error_hash, state.config.max_identical_errors)?
            {
                state.logs.append(&AttemptLog {
                    timestamp_ms: state::now_ms(),
                    attempt,
                    milestone: milestone_label.clone(),
                    command: command.clone(),
                    file: Some(file_str),
                    line: Some(diagnostic.line),
                    error_code: diagnostic.code.clone(),
                    error_message: diagnostic.message.clone(),
                    error_hash: hash.clone(),
                    patch_summary: Some(format!(
                        "halted after {identical_count} identical failures"
                    )),
                    added_dependencies: Vec::new(),
                    outcome: AttemptOutcome::LoopDetected,
                })?;
                return Ok(RepairReport {
                    status: RepairStatus::LoopDetected {
                        error_hash: hash,
                        identical_count,
                    },
                    command,
                    attempts_run,
                    milestone: milestone.cloned(),
                    checkpoint,
                    installed_dependencies,
                    applied_patches,
                    packets,
                    final_check: current_check,
                });
            }

            // Step 4: Surgical knowledge extraction (Tree-sitter slice + local API sniffing).
            observe(BuildRepairEvent::Progress(RepairEvent::Slicing(
                &diagnostic,
            )))
            .map_err(EngineError::Progress)?;
            let implementation = if direct_goal.is_some()
                && repair::assertion::is_python_test_assertion(&diagnostic)
            {
                let Some(implementation) =
                    repair::assertion::implementation_for_assertion(workspace, &diagnostic)
                else {
                    return Ok(RepairReport {
                        status: RepairStatus::UnparseableFailure,
                        command,
                        attempts_run,
                        milestone: milestone.cloned(),
                        checkpoint,
                        installed_dependencies,
                        applied_patches,
                        packets,
                        final_check: current_check,
                    });
                };
                Some(implementation)
            } else {
                None
            };
            let target = implementation.as_ref().unwrap_or(&diagnostic);
            let extracted = self.knowledge.extract(workspace, target)?;
            observe(BuildRepairEvent::Progress(RepairEvent::Slice(
                &extracted.code_context,
            )))
            .map_err(EngineError::Progress)?;

            // Step 5: Assemble token-budgeted XML RepairPacket.
            let recent_failures = state.logs.recent_failures(4)?;
            let packer_input =
                PackerInput::from_pipeline(milestone, &diagnostic, &extracted, &recent_failures);
            let packet = packet_builder.build_for_repair(
                &packer_input,
                direct_goal,
                implementation.as_ref().map(|_| file_str.as_str()),
            );
            packets.push(packet.clone());

            let static_prefix = build_static_repair_prefix(
                &state.agents,
                direct_goal.is_some(),
                implementation.is_some(),
                target.language,
            );
            let repair_prompt = RepairPrompt {
                static_prefix,
                dynamic_packet: packet.xml,
            };
            observe(BuildRepairEvent::Progress(RepairEvent::Prompt {
                static_prefix: &repair_prompt.static_prefix,
                dynamic_packet: &repair_prompt.dynamic_packet,
            }))
            .map_err(EngineError::Progress)?;

            // Step 6: Invoke LlmRuntime (RigRuntime + Ollama in production, or test runtime).
            let llm_response = match self.runtime.repair(&repair_prompt).await {
                Ok(resp) => resp,
                Err(err) => {
                    state.logs.append(&AttemptLog {
                        timestamp_ms: state::now_ms(),
                        attempt,
                        milestone: milestone_label.clone(),
                        command: command.clone(),
                        file: Some(file_str),
                        line: Some(diagnostic.line),
                        error_code: diagnostic.code.clone(),
                        error_message: diagnostic.message.clone(),
                        error_hash,
                        patch_summary: Some(format!("agent error: {err}")),
                        added_dependencies: Vec::new(),
                        outcome: AttemptOutcome::AgentError,
                    })?;
                    continue;
                }
            };

            let payload = llm_response.data;
            for patch in &payload.patches {
                observe(BuildRepairEvent::Progress(RepairEvent::PatchProposed(
                    patch,
                )))
                .map_err(EngineError::Progress)?;
            }
            if let Some(implementation) = &implementation
                && let Some(patch) = payload.patches.iter().find(|patch| {
                    !patcher::validator::normalize_safe_relative_path(&patch.file)
                        .is_ok_and(|path| path == implementation.file)
                })
            {
                state.logs.append(&AttemptLog {
                    timestamp_ms: state::now_ms(),
                    attempt,
                    milestone: milestone_label.clone(),
                    command: command.clone(),
                    file: Some(file_str),
                    line: Some(diagnostic.line),
                    error_code: diagnostic.code.clone(),
                    error_message: diagnostic.message.clone(),
                    error_hash,
                    patch_summary: Some(format!(
                        "rejected patch to '{}': repair the implementation at '{}' and preserve the verification test",
                        patch.file,
                        implementation.file.display()
                    )),
                    added_dependencies: Vec::new(),
                    outcome: AttemptOutcome::PatchRejected,
                })?;
                continue;
            }
            let mut added_deps_this_attempt = Vec::new();

            // Install any model-requested allowlisted dependencies.
            if allow_dependency_install
                && !payload.add_dependencies.is_empty()
                && let Some(ecosystem) = ecosystem_for_language(diagnostic.language)
            {
                for dep in &payload.add_dependencies {
                    let key = (ecosystem, dep.clone());
                    if installed_pkg_keys.contains(&key) {
                        continue;
                    }
                    if let Ok(res) = runner.install_dependency(workspace, ecosystem, dep).await {
                        if res.success {
                            installed_pkg_keys.insert(key);
                            added_deps_this_attempt.push(dep.clone());
                        }
                        installed_dependencies.push(res);
                    }
                }
            }

            // Step 7: Safe Patcher (strip prose/fences, reject lazy truncations, enforce AGENTS.md,
            // validate syntax via Tree-sitter, commit atomically via repair::tree_sitter::apply_patch).
            let patch_summary = if !payload.patches.is_empty() {
                const MAX_SUMMARY_FILES: usize = 3;
                let mut summaries = Vec::new();
                match self.patcher.try_apply_patches(
                    workspace,
                    &state.agents,
                    &payload.patches,
                    Some(&extracted.code_context),
                    |file, original, replacement| {
                        if summaries.len() < MAX_SUMMARY_FILES {
                            summaries.push(summarize_repair_edit(file, original, replacement));
                        }
                        observe(BuildRepairEvent::FileProposed {
                            file,
                            original,
                            replacement,
                        })
                        .map_err(SafePatchError::Observer)
                    },
                ) {
                    Ok(applied) => {
                        observe(BuildRepairEvent::FilesApplied(&applied))
                            .map_err(EngineError::Progress)?;
                        let omitted = applied.len().saturating_sub(summaries.len());
                        if omitted > 0 {
                            summaries.push(format!("{omitted} more"));
                        }
                        applied_patches.extend(applied);
                        format!("patched {}", summaries.join(", "))
                    }
                    Err(SafePatchError::Observer(error)) => {
                        return Err(EngineError::Progress(error));
                    }
                    Err(patch_err) => {
                        state.logs.append(&AttemptLog {
                            timestamp_ms: state::now_ms(),
                            attempt,
                            milestone: milestone_label.clone(),
                            command: command.clone(),
                            file: Some(file_str),
                            line: Some(diagnostic.line),
                            error_code: diagnostic.code.clone(),
                            error_message: diagnostic.message.clone(),
                            error_hash,
                            patch_summary: Some(format!("rejected patch: {patch_err}")),
                            added_dependencies: added_deps_this_attempt,
                            outcome: AttemptOutcome::PatchRejected,
                        })?;
                        continue;
                    }
                }
            } else if !added_deps_this_attempt.is_empty() {
                format!("installed {}", added_deps_this_attempt.join(", "))
            } else {
                state.logs.append(&AttemptLog {
                    timestamp_ms: state::now_ms(),
                    attempt,
                    milestone: milestone_label.clone(),
                    command: command.clone(),
                    file: Some(file_str),
                    line: Some(diagnostic.line),
                    error_code: diagnostic.code.clone(),
                    error_message: diagnostic.message.clone(),
                    error_hash,
                    patch_summary: Some("empty repair payload".into()),
                    added_dependencies: Vec::new(),
                    outcome: AttemptOutcome::PatchRejected,
                })?;
                continue;
            };

            // Step 8: Post-patch verification run.
            let next_check = run_repair_check(workspace, runner, &command, &mut observe).await?;
            if next_check.success {
                state.logs.append(&AttemptLog {
                    timestamp_ms: state::now_ms(),
                    attempt,
                    milestone: milestone_label.clone(),
                    command: command.clone(),
                    file: Some(file_str),
                    line: Some(diagnostic.line),
                    error_code: diagnostic.code.clone(),
                    error_message: diagnostic.message.clone(),
                    error_hash,
                    patch_summary: Some(patch_summary),
                    added_dependencies: added_deps_this_attempt,
                    outcome: AttemptOutcome::Resolved,
                })?;
                return Ok(RepairReport {
                    status: RepairStatus::Resolved,
                    command,
                    attempts_run,
                    milestone: milestone.cloned(),
                    checkpoint,
                    installed_dependencies,
                    applied_patches,
                    packets,
                    final_check: next_check,
                });
            }

            // Determine whether the patch fixed the previous error (new hash) or left it identical.
            let next_hash = next_check.diagnostics.first().map(|d| {
                compute_error_hash(
                    Some(&d.file.display().to_string()),
                    Some(d.line),
                    d.code.as_deref(),
                    &d.message,
                )
            });
            let outcome = if next_hash.as_deref() == Some(error_hash.as_str()) {
                AttemptOutcome::VerificationFailed
            } else {
                AttemptOutcome::Patched
            };

            state.logs.append(&AttemptLog {
                timestamp_ms: state::now_ms(),
                attempt,
                milestone: milestone_label.clone(),
                command: command.clone(),
                file: Some(file_str),
                line: Some(diagnostic.line),
                error_code: diagnostic.code.clone(),
                error_message: diagnostic.message.clone(),
                error_hash,
                patch_summary: Some(patch_summary),
                added_dependencies: added_deps_this_attempt,
                outcome,
            })?;

            current_check = next_check;
        }

        Ok(RepairReport {
            status: RepairStatus::MaxAttemptsExceeded,
            command,
            attempts_run,
            milestone: milestone.cloned(),
            checkpoint,
            installed_dependencies,
            applied_patches,
            packets,
            final_check: current_check,
        })
    }
}

fn summarize_repair_edit(file: &Path, original: &str, replacement: &str) -> String {
    let mut before = original.lines();
    let mut after = replacement.lines();
    let edit = loop {
        match (before.next(), after.next()) {
            (Some(old), Some(new)) if old == new => continue,
            (Some(old), Some(new)) => {
                break format!(
                    "{} → {}",
                    repair_edit_excerpt(old),
                    repair_edit_excerpt(new)
                );
            }
            (Some(old), None) => break format!("removed {}", repair_edit_excerpt(old)),
            (None, Some(new)) => break format!("added {}", repair_edit_excerpt(new)),
            (None, None) => break "changed line endings".into(),
        }
    };
    format!("{} ({edit})", repair_edit_excerpt(&file.to_string_lossy()))
}

fn repair_edit_excerpt(value: &str) -> String {
    let mut chars = value.trim().chars().filter(|ch| !ch.is_control());
    let mut excerpt: String = chars.by_ref().take(80).collect();
    if chars.next().is_some() {
        excerpt.push('…');
    }
    if excerpt.is_empty() {
        excerpt.push_str("blank line");
    }
    excerpt
}

async fn run_repair_check(
    workspace: &Path,
    runner: &CommandRunner,
    command: &str,
    observe: &mut (impl FnMut(BuildRepairEvent<'_>) -> Result<(), String> + Send),
) -> Result<CheckResult, EngineError> {
    observe(BuildRepairEvent::Progress(RepairEvent::Checking)).map_err(EngineError::Progress)?;
    let check = runner.run_check(workspace, command).await?;
    observe(BuildRepairEvent::Checked(&check)).map_err(EngineError::Progress)?;
    Ok(check)
}

fn build_static_repair_prefix(
    agents: &AgentsRules,
    direct: bool,
    test_assertion: bool,
    language: DiagnosticLanguage,
) -> String {
    let milestone = if direct { "" } else { "<milestone>, " };
    let mut prefix = format!(
        "The user prompt is an XML RepairPacket with {milestone}<error>, <broken_code>, <knowledge>, and <previous_attempts>. \
         Use exact signatures from <knowledge>, return complete replacement code with NO placeholders (`// ...`, `# ...`), \
         and copy `original_snippet` verbatim from `<broken_code>`.",
    );
    if direct {
        prefix.push_str(
            "\nUse any <goal> text as the user's intended repair objective. Diagnose and fix the \
             current check failure using the supplied source and observed error.",
        );
        if language != DiagnosticLanguage::Unknown {
            prefix.push_str(&format!(
                "\nThe verifier reported a {language:?} diagnostic. Keep the source language."
            ));
        }
    }
    if test_assertion {
        prefix.push_str(
            "\nThe error location is a verification test. Preserve the test and patch only the \
             identified implementation in <broken_code>.",
        );
    }
    if !agents.restricted_patterns.is_empty() {
        prefix.push_str("\nDo NOT modify any restricted path: ");
        prefix.push_str(&agents.restricted_patterns.join(", "));
    }
    prefix
}

fn ecosystem_for_language(lang: DiagnosticLanguage) -> Option<PackageEcosystem> {
    match lang {
        DiagnosticLanguage::Rust => Some(PackageEcosystem::Cargo),
        DiagnosticLanguage::Python => Some(PackageEcosystem::PythonUv),
        DiagnosticLanguage::TypeScript => Some(PackageEcosystem::Npm),
        DiagnosticLanguage::Unknown => None,
    }
}

#[cfg(all(test, unix))]
mod build_repair_tests {
    use std::fs;

    use async_trait::async_trait;

    use super::*;

    const ORIGINAL: &str = "def normalize(text):\n    return text.missing_method()\n";
    const INTERMEDIATE: &str =
        "def normalize(text):\n    return text.still_missing_method() < 'x'\n";
    const REPAIRED: &str = "def normalize(text):\n    return text.upper()\n";
    const GOAL: &str = "Return the uppercase text. Preserve the verification checks.";

    struct Runtime;

    #[async_trait]
    impl LlmRuntime for Runtime {
        async fn plan(&self, _: &str) -> Result<LlmResponse<ProjectPlan>, LlmError> {
            unreachable!("Build already has a failed check")
        }

        async fn generate_milestone(
            &self,
            _: &MilestonePrompt,
        ) -> Result<LlmResponse<GeneratedPayload>, LlmError> {
            unreachable!("Build already generated implementation files")
        }

        async fn repair(
            &self,
            prompt: &RepairPrompt,
        ) -> Result<LlmResponse<RepairPayload>, LlmError> {
            assert!(prompt.static_prefix.contains("Python diagnostic"));
            assert!(prompt.dynamic_packet.contains(GOAL));
            assert!(prompt.dynamic_packet.contains("AttributeError"));
            let (original, replacement) = if prompt.dynamic_packet.contains(INTERMEDIATE.trim_end())
            {
                let (_, history) = prompt
                    .dynamic_packet
                    .split_once("<previous_attempts>")
                    .unwrap();
                assert!(history.contains(
                        "patched engine.py (return text.missing_method() → return text.still_missing_method() &lt; 'x')"
                    ));
                (INTERMEDIATE, REPAIRED)
            } else {
                assert!(prompt.dynamic_packet.contains(ORIGINAL.trim_end()));
                (ORIGINAL, INTERMEDIATE)
            };
            Ok(LlmResponse {
                data: RepairPayload {
                    patches: vec![FilePatch {
                        file: "engine.py".into(),
                        original_snippet: original.trim_end().into(),
                        replacement_snippet: replacement.trim_end().into(),
                    }],
                    add_dependencies: Vec::new(),
                },
                usage: Default::default(),
                attempts: 1,
            })
        }
    }

    #[tokio::test]
    async fn repairs_the_given_failed_check_and_records_full_files_under_the_build_lock() {
        let workspace = tempfile::tempdir().unwrap();
        let workspace = workspace.path();
        let _lock = runner::WorkspaceLock::acquire(workspace).unwrap();
        let implementation = workspace.join("engine.py");
        fs::write(&implementation, ORIGINAL).unwrap();
        fs::write(
            workspace.join("verify.py"),
            "from pathlib import Path\nfrom engine import normalize\nwith Path('runs').open('a') as f:\n    f.write('check\\n')\nassert normalize('fixture') == 'FIXTURE'\n",
        )
        .unwrap();
        let runner = CommandRunner::default();
        let failed = runner
            .run_check(workspace, "python3 verify.py")
            .await
            .unwrap();
        assert!(!failed.success);
        let state = WorkspaceState::load(workspace).unwrap();
        let engine = SisuEngine::new(Arc::new(Runtime));

        let result = engine
            .repair_after_build(
                workspace,
                &state,
                &runner,
                failed.clone(),
                GOAL,
                1,
                |event| {
                    if matches!(event, BuildRepairEvent::FileProposed { .. }) {
                        return Err("journal is unavailable".into());
                    }
                    Ok(())
                },
            )
            .await;
        assert!(
            matches!(result, Err(EngineError::Progress(error)) if error == "journal is unavailable")
        );
        assert_eq!(fs::read_to_string(&implementation).unwrap(), ORIGINAL);

        let mut steps = Vec::new();
        let mut current_source = ORIGINAL;
        let report = engine
            .repair_after_build(workspace, &state, &runner, failed, GOAL, 2, |event| {
                match event {
                    BuildRepairEvent::FileProposed {
                        file,
                        original,
                        replacement,
                    } => {
                        assert_eq!(file, Path::new("engine.py"));
                        assert_eq!(original, current_source);
                        assert_eq!(fs::read_to_string(&implementation).unwrap(), current_source);
                        current_source = if current_source == ORIGINAL {
                            INTERMEDIATE
                        } else {
                            REPAIRED
                        };
                        assert_eq!(replacement, current_source);
                        steps.push("proposed");
                    }
                    BuildRepairEvent::FilesApplied(applied) => {
                        assert_eq!(applied[0].file, Path::new("engine.py"));
                        assert_eq!(fs::read_to_string(&implementation).unwrap(), current_source);
                        steps.push("applied");
                    }
                    BuildRepairEvent::Progress(RepairEvent::Checking) => steps.push("checking"),
                    BuildRepairEvent::Checked(check) => {
                        steps.push(if check.success { "passed" } else { "failed" });
                    }
                    _ => {}
                }
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(report.status, RepairStatus::Resolved);
        assert_eq!(report.attempts_run, 2);
        assert!(report.checkpoint.is_none());
        assert_eq!(
            steps,
            [
                "proposed", "applied", "checking", "failed", "proposed", "applied", "checking",
                "passed"
            ]
        );
        assert_eq!(
            fs::read_to_string(workspace.join("runs")).unwrap(),
            "check\ncheck\ncheck\n"
        );
    }
}
