//! `sisu-core`: Sisu's model-agnostic, deterministic code repair and execution engine.
//!
//! Pipeline stages wired into [`SisuEngine`]:
//! `state` -> `runner` -> `knowledge` -> `packer` -> `agent` -> `patcher` -> `runner`.

pub mod agent;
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
    /// Check command failed, but no file/line diagnostic could be extracted from output.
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
        let workspace = workspace.as_ref();
        let state = WorkspaceState::load(workspace)?;
        let command = command_override
            .map(str::to_string)
            .or_else(|| state.config.resolve_check_command(workspace))
            .ok_or(EngineError::NoCheckCommand)?;

        let max_attempts = max_attempts_override
            .unwrap_or(state.config.max_repair_attempts)
            .max(1);

        let mut runner = self.runner.clone();
        runner.timeout = std::time::Duration::from_secs(state.config.command_timeout_secs);

        let milestone_label = state.active_milestone.as_ref().map(|m| m.render_concise());

        // Step 1: Initial verification check.
        let mut current_check = runner.run_check(workspace, &command).await?;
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

        let mut installed_dependencies: Vec<DependencyInstallResult> = Vec::new();
        let mut installed_pkg_keys: HashSet<(PackageEcosystem, String)> = HashSet::new();
        let mut applied_patches: Vec<AppliedPatch> = Vec::new();
        let mut packets: Vec<RepairPacket> = Vec::new();
        let mut attempts_run = 0usize;

        let packet_builder =
            PacketBuilder::new(PacketBudget::with_max_tokens(state.config.token_budget));

        for attempt in 1..=max_attempts {
            attempts_run = attempt;

            // Step 3a: Handle missing-package diagnostics via allowlisted dependency installation.
            if state.config.allow_dependency_install && !current_check.missing_packages.is_empty() {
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
                    current_check = runner.run_check(workspace, &command).await?;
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
                            milestone: state.active_milestone,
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
                    milestone: state.active_milestone,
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
                    milestone: state.active_milestone,
                    checkpoint,
                    installed_dependencies,
                    applied_patches,
                    packets,
                    final_check: current_check,
                });
            }

            // Step 4: Surgical knowledge extraction (Tree-sitter slice + local API sniffing).
            let extracted = self.knowledge.extract(workspace, &diagnostic)?;

            // Step 5: Assemble token-budgeted XML RepairPacket.
            let recent_failures = state.logs.recent_failures(4)?;
            let packer_input = PackerInput::from_pipeline(
                state.active_milestone.as_ref(),
                &diagnostic,
                &extracted,
                &recent_failures,
            );
            let packet = packet_builder.build(&packer_input);
            packets.push(packet.clone());

            let static_prefix = build_static_repair_prefix(&state.agents);
            let repair_prompt = RepairPrompt {
                static_prefix,
                dynamic_packet: packet.xml,
            };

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
            let mut added_deps_this_attempt = Vec::new();

            // Install any model-requested allowlisted dependencies.
            if state.config.allow_dependency_install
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
                match self.patcher.apply_patches(
                    workspace,
                    &state.agents,
                    &payload.patches,
                    Some(&extracted.code_context),
                ) {
                    Ok(applied) => {
                        let summary = applied
                            .iter()
                            .map(|p| p.file.display().to_string())
                            .collect::<Vec<_>>()
                            .join(", ");
                        applied_patches.extend(applied);
                        format!("patched {summary}")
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
            let next_check = runner.run_check(workspace, &command).await?;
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
                    milestone: state.active_milestone,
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
            milestone: state.active_milestone,
            checkpoint,
            installed_dependencies,
            applied_patches,
            packets,
            final_check: current_check,
        })
    }
}

fn build_static_repair_prefix(agents: &AgentsRules) -> String {
    let mut prefix = String::from(
        "The user prompt is an XML RepairPacket with <milestone>, <error>, <broken_code>, <knowledge>, and <previous_attempts>. \
         Use exact signatures from <knowledge>, return complete replacement code with NO placeholders (`// ...`, `# ...`), \
         and copy `original_snippet` verbatim from `<broken_code>`.",
    );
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
