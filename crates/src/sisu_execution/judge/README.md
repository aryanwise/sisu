# `sisu_execution::judge`

The **Judge** stage is an optional post-verification semantic reviewer that runs **only after `checker/` passes** and **only when explicitly enabled**.

---

## Workflow

1. **Precondition**: Never runs on failing builds — invoked only after all deterministic `checker/` gates (diff, AST symbols, isolated verification commands) pass and `ShadowGit::snapshot` has recorded the verified passing state.
2. **Model & Prompt Flexibility (`JudgeConfig`)**
   - Can either **reuse the primary `ExecutionLlm` / `rig::Agent`** OR attach a **separate `ModelConfig`** (built via `JudgeConfig::build_separate_client(&sisu_home)`).
   - Combines `BASE_JUDGE_SYSTEM_PROMPT` (checking intent alignment, hardcoded outputs, test-gaming, and shortcuts) with an optional user-defined `user_prompt`.
3. **Bounded Revision Guarantee (Max 1 Pass)**
   - Inspects the milestone diff (`ShadowGit::diff_patch_from`) and target files and returns structured JSON `JudgeVerdict { approved, issues, suggested_revision }`.
   - If `approved == true`: milestone finishes cleanly.
   - If `approved == false`: triggers **at most 1 bounded revision** through the builder LLM, runs Tree-sitter syntax pre-check + permitted-path validation + full `MilestoneChecker::verify_milestone`:
     - If the revision passes `checker/`: records a fresh snapshot and re-judges once without further loops.
     - If the revision breaks `checker/`: rolls back immediately via `ShadowGit::rollback(passing_snapshot)` so a judge revision can **never** regress a verified passing milestone.

---

## Key Types & Functions

| Symbol | Purpose |
| :--- | :--- |
| `BASE_JUDGE_SYSTEM_PROMPT` | Base semantic judge instructions catching hardcoding and shortcuts. |
| `JudgeConfig` | Enables/disables judging, attaches optional separate `ModelConfig`, and appends optional user prompt. |
| `JudgeVerdict` | Structured verdict (`approved`, `issues`, `suggested_revision`). |
| `JudgeOutcome` | Captures initial/final verdicts, revision attempt status, and safe rollback flag. |
| `MilestoneJudge::review_and_optionally_revise` | Runs review + at most 1 bounded checker-gated revision pass. |
