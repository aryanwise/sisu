use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;

use super::checker::{CheckReport, CommandCheckResult};
use super::judge::JudgeOutcome;
use super::plan::{MilestonePlan, PlannedMilestone};
use super::repair::RepairAttemptRecord;
use super::{ExecutionLlm, ExecutionPhase, LlmRequestOptions};

/// Progress reported on the worker running the execution pipeline.
#[derive(Debug, Clone)]
pub enum ExecutionEvent {
    PlanStarted,
    PlanReady(MilestonePlan),
    MilestoneStarted {
        milestone: PlannedMilestone,
        checkpoint: String,
    },
    PhaseStarted {
        milestone_id: String,
        phase: &'static str,
    },
    Retrieval {
        milestone_id: Option<String>,
        attempt: Option<u32>,
        log_ids: Vec<i64>,
    },
    VerifierFinished {
        milestone_id: String,
        attempt: Option<u32>,
        result: CommandCheckResult,
    },
    CheckFinished {
        milestone_id: String,
        report: CheckReport,
    },
    RepairStarted {
        milestone_id: String,
        attempt: u32,
        max_attempts: u32,
    },
    RepairFinished {
        milestone_id: String,
        attempt: RepairAttemptRecord,
    },
    JudgeFinished {
        milestone_id: String,
        outcome: JudgeOutcome,
    },
    MilestoneFinished {
        milestone_id: String,
        passed: bool,
        checkpoint: Option<String>,
        patch: Option<String>,
    },
    RolledBack {
        milestone_id: String,
        checkpoint: String,
    },
}

/// Execution stopped at a safe boundary and any active milestone was cleaned up.
#[derive(Debug)]
pub struct ExecutionCancelled;

impl fmt::Display for ExecutionCancelled {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("execution cancelled")
    }
}

impl std::error::Error for ExecutionCancelled {}

#[derive(Clone, Copy, Default)]
pub(super) struct RunProgress<'a> {
    cancel: Option<&'a AtomicBool>,
    observer: Option<&'a dyn Fn(ExecutionEvent)>,
}

impl<'a> RunProgress<'a> {
    pub(super) fn new(cancel: &'a AtomicBool, observer: &'a dyn Fn(ExecutionEvent)) -> Self {
        Self {
            cancel: Some(cancel),
            observer: Some(observer),
        }
    }

    pub(super) fn observed(self) -> bool {
        self.observer.is_some()
    }

    pub(super) fn check(self) -> Result<()> {
        if self.cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err(ExecutionCancelled.into());
        }
        Ok(())
    }

    pub(super) async fn complete(
        self,
        llm: &dyn ExecutionLlm,
        prompt: &str,
        phase: ExecutionPhase,
    ) -> Result<String> {
        self.check()?;
        let mut response = llm.complete_with_options(prompt, LlmRequestOptions::for_phase(phase));
        if self.cancel.is_none() {
            return response.await;
        }

        loop {
            tokio::select! {
                result = &mut response => {
                    self.check()?;
                    return result;
                }
                () = tokio::time::sleep(Duration::from_millis(50)) => self.check()?,
            }
        }
    }

    pub(super) fn emit(self, event: impl FnOnce() -> ExecutionEvent) {
        if let Some(observer) = self.observer {
            observer(event());
        }
    }

    pub(super) fn phase(self, milestone_id: &str, phase: &'static str) {
        self.emit(|| ExecutionEvent::PhaseStarted {
            milestone_id: milestone_id.to_owned(),
            phase,
        });
    }

    pub(super) fn retrieval(
        self,
        milestone_id: Option<&str>,
        attempt: Option<u32>,
        log_ids: &[i64],
    ) {
        if !log_ids.is_empty() {
            self.emit(|| ExecutionEvent::Retrieval {
                milestone_id: milestone_id.map(str::to_owned),
                attempt,
                log_ids: log_ids.to_vec(),
            });
        }
    }

    pub(super) fn repair_finished(self, milestone_id: &str, attempt: &RepairAttemptRecord) {
        self.emit(|| ExecutionEvent::RepairFinished {
            milestone_id: milestone_id.to_owned(),
            attempt: attempt.clone(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sisu_execution::BoxFuture;

    struct PendingModel<'a>(&'a AtomicBool);

    impl ExecutionLlm for PendingModel<'_> {
        fn complete<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<String>> {
            Box::pin(async move {
                self.0.store(true, Ordering::Release);
                std::future::pending().await
            })
        }
    }

    #[tokio::test]
    async fn stop_drops_pending_provider_wait() {
        let started = AtomicBool::new(false);
        let cancel = AtomicBool::new(false);
        let model = PendingModel(&started);
        let progress = RunProgress::new(&cancel, &|_| {});
        let stop = async {
            while !started.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
            cancel.store(true, Ordering::Release);
        };
        let (response, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(
                progress.complete(&model, "test", ExecutionPhase::Build),
                stop
            )
        })
        .await
        .expect("Stop must not wait for the provider");
        assert!(response.unwrap_err().is::<ExecutionCancelled>());
    }
}
