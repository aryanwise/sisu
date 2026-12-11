use std::collections::{BTreeMap, HashMap};

use gpui::{AnyElement, Context, SharedString, Styled, div, prelude::*, px, rgb};
use sisu::sisu_execution::{
    ExecutionEvent,
    checker::{CheckReport, CommandCheckResult},
    judge::JudgeOutcome,
    plan::PlannedMilestone,
    repair::RepairAttemptRecord,
};
use sisu::sisu_search::RerankLogRecord;
use sisu::sisu_specs::{ExecutionMode, MilestoneStatus, WorkspaceState};

use crate::SisuApp;
use crate::view::{ACCENT, BORDER, DIM, ERROR, FOREGROUND, SUCCESS, SURFACE, button};
use crate::worker::RunStatus;

#[derive(Default)]
pub(crate) struct RunTimeline {
    runs: Vec<RunEntry>,
    expanded: HashMap<String, bool>,
}

struct RunEntry {
    prompt: String,
    mode: ExecutionMode,
    planning: bool,
    replans: usize,
    retrieval: Vec<i64>,
    milestones: Vec<MilestoneEntry>,
    status: Option<RunStatus>,
}

struct MilestoneEntry {
    plan: PlannedMilestone,
    status: String,
    active: bool,
    failed: bool,
    checkpoint: Option<String>,
    snapshot: Option<String>,
    patch: Option<String>,
    check: Option<CheckReport>,
    verifier_results: Vec<(Option<u32>, CommandCheckResult)>,
    repairs: BTreeMap<u32, Option<RepairAttemptRecord>>,
    retrieval: Vec<i64>,
    judge: Option<JudgeOutcome>,
}

impl MilestoneEntry {
    fn new(plan: PlannedMilestone) -> Self {
        Self {
            plan,
            status: "Pending".into(),
            active: false,
            failed: false,
            checkpoint: None,
            snapshot: None,
            patch: None,
            check: None,
            verifier_results: Vec::new(),
            repairs: BTreeMap::new(),
            retrieval: Vec::new(),
            judge: None,
        }
    }
}

impl RunEntry {
    fn milestone(&mut self, id: &str) -> Option<&mut MilestoneEntry> {
        self.milestones.iter_mut().find(|row| row.plan.id == id)
    }
}

impl RunTimeline {
    pub(crate) fn start(&mut self, prompt: String, mode: ExecutionMode) {
        self.runs.push(RunEntry {
            prompt,
            mode,
            planning: false,
            replans: 0,
            retrieval: Vec::new(),
            milestones: Vec::new(),
            status: None,
        });
    }

    pub(crate) fn finish(&mut self, status: RunStatus) {
        if let Some(run) = self.runs.last_mut() {
            if let Some(milestone) = run.milestones.iter_mut().find(|milestone| milestone.active) {
                milestone.active = false;
                match &status {
                    RunStatus::Cancelled => milestone.status = "Stopped".into(),
                    RunStatus::Failed(_) => {
                        milestone.status = "Failed".into();
                        milestone.failed = true;
                    }
                    RunStatus::Succeeded => {}
                }
            }
            run.status = Some(status);
        }
    }

    pub(crate) fn apply(&mut self, event: ExecutionEvent) {
        let Some(run) = self.runs.last_mut() else {
            return;
        };
        match event {
            ExecutionEvent::PlanStarted => run.planning = true,
            ExecutionEvent::PlanReady(plan) => {
                run.planning = false;
                run.replans = plan.replan_attempts;
                run.milestones = plan
                    .milestones
                    .into_iter()
                    .map(|milestone| {
                        let mut row = MilestoneEntry::new(milestone);
                        if run.mode == ExecutionMode::Plan {
                            row.status = "Planned".into();
                        }
                        row
                    })
                    .collect();
                run.retrieval.extend(plan.plan_log_ids);
            }
            ExecutionEvent::MilestoneStarted {
                milestone,
                checkpoint,
            } => {
                let mut row = MilestoneEntry::new(milestone);
                row.active = true;
                row.status = "Building".into();
                row.checkpoint = Some(checkpoint);
                if let Some(old) = run.milestone(&row.plan.id) {
                    *old = row;
                } else {
                    run.milestones.push(row);
                }
            }
            ExecutionEvent::PhaseStarted {
                milestone_id,
                phase,
            } => {
                if let Some(row) = run.milestone(&milestone_id) {
                    row.status = match phase {
                        "build" => "Building",
                        "checker" => "Verifying",
                        "repair" => "Repairing",
                        "judge" | "judge_revision" => "Reviewing",
                        other => other,
                    }
                    .into();
                }
            }
            ExecutionEvent::Retrieval {
                milestone_id,
                log_ids,
                ..
            } => {
                if let Some(id) = milestone_id {
                    if let Some(row) = run.milestone(&id) {
                        row.retrieval.extend(log_ids);
                    }
                } else {
                    run.retrieval.extend(log_ids);
                }
            }
            ExecutionEvent::VerifierFinished {
                milestone_id,
                attempt,
                result,
            } => {
                if let Some(row) = run.milestone(&milestone_id) {
                    row.failed |= !result.passed;
                    row.verifier_results.push((attempt, result));
                }
            }
            ExecutionEvent::CheckFinished {
                milestone_id,
                report,
            } => {
                if let Some(row) = run.milestone(&milestone_id) {
                    row.failed = !report.passed;
                    row.check = Some(report);
                }
            }
            ExecutionEvent::RepairStarted {
                milestone_id,
                attempt,
                max_attempts,
            } => {
                if let Some(row) = run.milestone(&milestone_id) {
                    row.status = format!("Repairing {attempt}/{max_attempts}");
                    row.repairs.entry(attempt).or_insert(None);
                }
            }
            ExecutionEvent::RepairFinished {
                milestone_id,
                attempt,
            } => {
                if let Some(row) = run.milestone(&milestone_id) {
                    row.repairs.insert(attempt.attempt, Some(attempt));
                }
            }
            ExecutionEvent::JudgeFinished {
                milestone_id,
                outcome,
            } => {
                if let Some(row) = run.milestone(&milestone_id) {
                    row.judge = Some(outcome);
                }
            }
            ExecutionEvent::MilestoneFinished {
                milestone_id,
                passed,
                checkpoint,
                patch,
            } => {
                if let Some(row) = run.milestone(&milestone_id) {
                    row.active = false;
                    row.failed = !passed;
                    if passed {
                        row.status = "Passed".into();
                    } else if row.status != "Rolled back" {
                        row.status = "Failed".into();
                    }
                    row.snapshot = checkpoint;
                    row.patch = patch;
                }
            }
            ExecutionEvent::RolledBack {
                milestone_id,
                checkpoint,
            } => {
                if let Some(row) = run.milestone(&milestone_id) {
                    row.active = false;
                    row.failed = true;
                    row.status = "Rolled back".into();
                    row.checkpoint = Some(checkpoint);
                }
            }
        }
    }

    pub(crate) fn render(
        &self,
        cx: &Context<SisuApp>,
        state: Option<&WorkspaceState>,
        attached: bool,
        telemetry: &BTreeMap<i64, RerankLogRecord>,
        font: &SharedString,
    ) -> Vec<AnyElement> {
        if self.runs.is_empty() {
            return match state
                .filter(|state| !state.milestones.is_empty() || state.last_error.is_some())
            {
                Some(state) => self.persisted(cx, state),
                None => vec![
                    div()
                        .py_12()
                        .text_sm()
                        .text_color(rgb(DIM))
                        .child(if attached {
                            "Describe a change to start a run."
                        } else {
                            "Open or create a workspace to get started."
                        })
                        .into_any_element(),
                ],
            };
        }
        self.runs
            .iter()
            .enumerate()
            .map(|(index, run)| {
                let mut panel = div().flex().flex_col().gap_3();
                panel = panel.child(
                    div().flex().justify_end().child(
                        div()
                            .max_w(px(570.))
                            .rounded_md()
                            .bg(rgb(SURFACE))
                            .px_4()
                            .py_3()
                            .child(run.prompt.clone()),
                    ),
                );
                let plan_status = if !run.milestones.is_empty() {
                    let count = run.milestones.len();
                    let noun = if count == 1 {
                        "milestone"
                    } else {
                        "milestones"
                    };
                    if run.replans == 0 {
                        format!("Plan ready · {count} {noun}")
                    } else {
                        format!("Plan ready · {count} {noun} · {} replan", run.replans)
                    }
                } else if run.status.is_some() {
                    "Plan unavailable".into()
                } else if run.planning {
                    "Planning…".into()
                } else {
                    "Preparing workspace…".into()
                };
                panel = panel.child(div().text_sm().text_color(rgb(DIM)).child(plan_status));
                if !run.retrieval.is_empty() {
                    panel = panel.child(self.disclosure(
                        cx,
                        format!("{index}-plan-retrieval"),
                        "Plan retrieval",
                        false,
                        retrieval_rows(&run.retrieval, telemetry).into_any_element(),
                    ));
                }
                for row in &run.milestones {
                    panel = panel.child(self.milestone_view(cx, index, row, telemetry, font));
                }
                if let Some(status) = &run.status {
                    let (color, message) = match status {
                        RunStatus::Succeeded if run.mode == ExecutionMode::Plan => {
                            (SUCCESS, "Plan completed · source files unchanged".into())
                        }
                        RunStatus::Succeeded => (SUCCESS, "Build completed".into()),
                        RunStatus::Cancelled => (DIM, "Stopped".into()),
                        RunStatus::Failed(message) => (ERROR, format!("Run failed · {message}")),
                    };
                    panel = panel.child(div().text_sm().text_color(rgb(color)).child(message));
                }
                panel.into_any_element()
            })
            .collect()
    }

    fn milestone_view(
        &self,
        cx: &Context<SisuApp>,
        run: usize,
        row: &MilestoneEntry,
        telemetry: &BTreeMap<i64, RerankLogRecord>,
        font: &SharedString,
    ) -> AnyElement {
        let key = format!("{run}-{}", row.plan.id);
        let open = self.is_open(&key, row.failed || row.status == "Planned");
        let status_color = if row.failed {
            ERROR
        } else if row.status == "Passed" {
            SUCCESS
        } else {
            DIM
        };
        let heading = button(key.clone(), if open { "▾" } else { "▸" })
            .w_full()
            .justify_start()
            .gap_2()
            .bg(rgb(SURFACE))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .line_clamp(1)
                    .text_color(rgb(FOREGROUND))
                    .child(row.plan.title.clone()),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(status_color))
                    .child(row.status.clone()),
            )
            .on_click(cx.listener(move |app, _, _, cx| {
                app.timeline.toggle(key.clone(), open);
                cx.notify();
            }));
        let mut card = div()
            .flex()
            .flex_col()
            .gap_2()
            .border_1()
            .border_color(rgb(BORDER))
            .rounded_md()
            .child(heading);
        if open {
            let id = format!("{run}-{}", row.plan.id);
            let mut detail = div().flex().flex_col().gap_2().p_3().text_sm().child(
                div()
                    .text_color(rgb(DIM))
                    .child(row.plan.description.clone()),
            );
            if !row.plan.target_files.is_empty() {
                detail = detail.child(
                    div()
                        .font_family(font.clone())
                        .text_xs()
                        .text_color(rgb(DIM))
                        .child(row.plan.target_files.join(" · ")),
                );
            }
            if let Some(ref snapshot) = row.snapshot {
                detail = detail.child(
                    div()
                        .text_xs()
                        .text_color(rgb(SUCCESS))
                        .child(format!("Snapshot {}", short_id(snapshot))),
                );
            } else if row.status == "Rolled back"
                && let Some(ref checkpoint) = row.checkpoint
            {
                detail = detail.child(
                    div()
                        .text_xs()
                        .text_color(rgb(DIM))
                        .child(format!("Restored {}", short_id(checkpoint))),
                );
            }
            if !row.verifier_results.is_empty() || row.check.is_some() {
                let mut verifier = div().flex().flex_col().gap_2();
                if let Some(ref check) = row.check {
                    for failure in &check.failures {
                        verifier =
                            verifier.child(div().text_color(rgb(ERROR)).child(failure.to_string()));
                    }
                }
                for (attempt, check) in &row.verifier_results {
                    let mut text = div().flex().flex_col().gap_1().child(
                        div()
                            .text_color(rgb(if check.passed { SUCCESS } else { ERROR }))
                            .child(format!(
                                "{}{} · exit {}",
                                attempt
                                    .map(|n| format!("Attempt {n} · "))
                                    .unwrap_or_default(),
                                check.command,
                                check.exit_code
                            )),
                    );
                    if !check.stdout.trim().is_empty() {
                        text = text.child(code_block(&check.stdout, font, false));
                    }
                    if !check.stderr.trim().is_empty() {
                        text = text.child(code_block(&check.stderr, font, false));
                    }
                    verifier = verifier.child(text);
                }
                detail = detail.child(self.disclosure(
                    cx,
                    format!("{id}-check"),
                    "Verification",
                    row.failed,
                    verifier.into_any_element(),
                ));
            }
            for (attempt, result) in &row.repairs {
                let (title, body) = match result {
                    Some(result) => (
                        format!(
                            "Repair attempt {attempt} · {}",
                            if result.checker_passed {
                                "Passed"
                            } else {
                                "Failed"
                            }
                        ),
                        repair_detail(result),
                    ),
                    None => (
                        format!("Repair attempt {attempt} · In progress"),
                        div()
                            .text_color(rgb(DIM))
                            .child("Waiting for the repair result…")
                            .into_any_element(),
                    ),
                };
                detail = detail.child(self.disclosure(
                    cx,
                    format!("{id}-repair-{attempt}"),
                    &title,
                    row.failed,
                    body,
                ));
            }
            if !row.retrieval.is_empty() {
                detail = detail.child(self.disclosure(
                    cx,
                    format!("{id}-retrieval"),
                    "Retrieved snippets",
                    row.failed,
                    retrieval_rows(&row.retrieval, telemetry).into_any_element(),
                ));
            }
            if let Some(patch) = &row.patch
                && !patch.is_empty()
            {
                detail = detail.child(self.disclosure(
                    cx,
                    format!("{id}-diff"),
                    "Diff",
                    row.failed,
                    code_block(patch, font, true),
                ));
            }
            if let Some(judge) = &row.judge {
                let title = if judge.final_verdict.approved {
                    "Judge approved"
                } else {
                    "Judge flagged issues"
                };
                let mut body = div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(judge.final_verdict.issues.iter().cloned());
                if judge.rolled_back_failed_revision {
                    body = body.child("Restored the verified snapshot after the revision failed.");
                }
                detail = detail.child(self.disclosure(
                    cx,
                    format!("{id}-judge"),
                    title,
                    false,
                    body.into_any_element(),
                ));
            }
            card = card.child(detail);
        }
        card.into_any_element()
    }

    fn persisted(&self, cx: &Context<SisuApp>, state: &WorkspaceState) -> Vec<AnyElement> {
        let mut rows = vec![
            div()
                .text_sm()
                .text_color(rgb(DIM))
                .child("Saved milestones")
                .into_any_element(),
        ];
        if let Some(error) = &state.last_error {
            rows.push(
                div()
                    .text_sm()
                    .text_color(rgb(ERROR))
                    .child(error.clone())
                    .into_any_element(),
            );
        }
        for milestone in &state.milestones {
            let (status, error) = match milestone.status {
                MilestoneStatus::Pending => ("Pending", false),
                MilestoneStatus::InProgress => ("Interrupted", true),
                MilestoneStatus::Completed => ("Passed", false),
                MilestoneStatus::Failed => ("Failed", true),
                MilestoneStatus::RolledBack => ("Rolled back", true),
            };
            let mut detail = div().flex().flex_col().gap_2().text_sm();
            if let Some(last_error) = &milestone.last_error {
                detail = detail.child(last_error.clone());
            }
            if let Some(checkpoint) = &milestone.checkpoint_commit {
                detail = detail.child(
                    div()
                        .text_color(rgb(DIM))
                        .child(format!("Base {}", short_id(checkpoint))),
                );
            }
            for attempt in &milestone.repair_diagnostics {
                let mut item = div().text_color(rgb(DIM)).child(format!(
                    "Repair attempt {} · {}",
                    attempt.attempt, attempt.escalation_level
                ));
                if let Some(parse_error) = &attempt.parse_error {
                    item = item.child(div().child(parse_error.clone()));
                }
                item = item.children(attempt.gate_failures.iter().cloned());
                detail = detail.child(item);
            }
            rows.push(self.disclosure(
                cx,
                format!("saved-{}", milestone.id),
                &format!("{} · {status}", milestone.title),
                error,
                detail.into_any_element(),
            ));
        }
        rows
    }

    fn disclosure(
        &self,
        cx: &Context<SisuApp>,
        key: String,
        title: &str,
        default: bool,
        detail: AnyElement,
    ) -> AnyElement {
        let open = self.is_open(&key, default);
        let label = format!("{}  {title}", if open { "▾" } else { "▸" });
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                button(key.clone(), label)
                    .justify_start()
                    .on_click(cx.listener(move |app, _, _, cx| {
                        app.timeline.toggle(key.clone(), open);
                        cx.notify();
                    })),
            )
            .when(open, |view| {
                view.child(
                    div()
                        .pl_3()
                        .border_l_1()
                        .border_color(rgb(BORDER))
                        .text_sm()
                        .child(detail),
                )
            })
            .into_any_element()
    }

    fn is_open(&self, key: &str, default: bool) -> bool {
        self.expanded.get(key).copied().unwrap_or(default)
    }

    fn toggle(&mut self, key: String, open: bool) {
        self.expanded.insert(key, !open);
    }
}

fn repair_detail(result: &RepairAttemptRecord) -> AnyElement {
    let mut detail = div()
        .flex()
        .flex_col()
        .gap_1()
        .child(result.escalation_level.to_string());
    if let Some(error) = &result.parse_error {
        detail = detail.child(div().text_color(rgb(ERROR)).child(error.clone()));
    }
    if result.skipped_duplicate {
        detail = detail.child("Duplicate patch skipped");
    }
    if result.syntax_precheck_failed {
        detail = detail.child("Patch failed syntax precheck");
    }
    if !result.path_check_ok {
        detail = detail.child("Patch did not pass path validation");
    }
    detail = detail.children(result.gate_failure_reasons.iter().cloned());
    if let Some(hash) = &result.patch_hash {
        detail = detail.child(
            div()
                .text_color(rgb(DIM))
                .child(format!("Patch {}", short_id(hash))),
        );
    }
    detail.into_any_element()
}

pub(crate) fn retrieval_view(row: &RerankLogRecord) -> AnyElement {
    let outcome = match row.checker_passed {
        Some(true) => "Passed",
        Some(false) => "Failed",
        None => "Outcome pending",
    };
    div()
        .flex()
        .flex_col()
        .gap_1()
        .border_b_1()
        .border_color(rgb(BORDER))
        .py_2()
        .child(
            div()
                .text_color(rgb(DIM))
                .text_xs()
                .child(format!("{} · {} · {outcome}", row.phase, row.pack_id)),
        )
        .child(div().line_clamp(3).child(row.query.clone()))
        .child(div().text_xs().text_color(rgb(ACCENT)).child(format!(
            "Selected  {}",
            if row.selected_ids.is_empty() {
                "None".into()
            } else {
                row.selected_ids.join(", ")
            }
        )))
        .child(div().text_xs().text_color(rgb(DIM)).child(format!(
            "Candidates  {}",
            if row.candidate_ids.is_empty() {
                "None".into()
            } else {
                row.candidate_ids.join(", ")
            }
        )))
        .into_any_element()
}

fn retrieval_rows(ids: &[i64], telemetry: &BTreeMap<i64, RerankLogRecord>) -> impl IntoElement {
    let mut ids = ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    div().flex().flex_col().children(ids.into_iter().map(|id| {
        telemetry.get(&id).map_or_else(
            || {
                div()
                    .text_color(rgb(DIM))
                    .child(format!("Retrieval #{id}"))
                    .into_any_element()
            },
            retrieval_view,
        )
    }))
}

pub(crate) fn code_block(text: &str, font: &SharedString, diff: bool) -> AnyElement {
    let mut block = div()
        .flex()
        .flex_col()
        .py_2()
        .bg(rgb(SURFACE))
        .rounded_md()
        .font_family(font.clone())
        .text_xs();
    for (index, line) in text.lines().enumerate() {
        if index == 320 {
            block = block.child(
                div()
                    .px_3()
                    .text_color(rgb(DIM))
                    .child("Additional lines omitted"),
            );
            break;
        }
        let (color, background) = if diff && line.starts_with('+') && !line.starts_with("+++") {
            (SUCCESS, 0x303C35)
        } else if diff && line.starts_with('-') && !line.starts_with("---") {
            (ERROR, 0x443336)
        } else if diff && (line.starts_with("@@") || line.starts_with("diff --git")) {
            (ACCENT, SURFACE)
        } else {
            (FOREGROUND, SURFACE)
        };
        let text: String = line.chars().take(400).collect();
        block = block.child(
            div()
                .px_3()
                .min_h(px(16.))
                .bg(rgb(background))
                .text_color(rgb(color))
                .child(text),
        );
    }
    block.into_any_element()
}

pub(crate) fn short_id(commit: &str) -> &str {
    commit.get(..8).unwrap_or(commit)
}
