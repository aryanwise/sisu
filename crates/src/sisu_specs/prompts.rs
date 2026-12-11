use serde::{Deserialize, Serialize};

use crate::sisu_specs::language_config::Language;
use crate::sisu_specs::mode_config::ExecutionMode;
use crate::sisu_specs::models_config::ModelConfig;
use crate::sisu_specs::shards::FrameworkSpec;
use crate::sisu_specs::workspace_state::WorkspaceSpec;

/// Explicit file-block start prefix used in Build, Repair, and Judge Revision outputs.
pub const FILE_BLOCK_START_PREFIX: &str = "<<<FILE:";

/// Explicit file-block start suffix closing the opening header line (`<<<FILE: path>>>`).
pub const FILE_BLOCK_SUFFIX: &str = ">>>";

/// Explicit file-block closing marker ending a raw file block.
pub const FILE_BLOCK_END: &str = "<<<END_FILE>>>";

/// Base system prompt shared across all sisu tasks.
pub const BASE_SYSTEM_PROMPT: &str = "\
You are sisu, a grounded code execution engine.
Rely strictly on workspace files, shard snippets, and tool diagnostics; never guess APIs or fabricate results.";

/// Mode prompt for `ExecutionMode::Build`.
pub const BUILD_MODE_PROMPT: &str = "\
Mode: BUILD.
Implement the task cleanly in permitted project files, preserve existing public symbols unless asked to change them, and ground framework APIs in provided shard snippets.";

/// Mode prompt for `ExecutionMode::Plan`.
pub const PLAN_MODE_PROMPT: &str = "\
Mode: PLAN.
Produce a compact, bounded execution plan as valid JSON without modifying files.";

/// Base system prompt used for post-verification semantic judging (single source
/// of truth imported by `sisu_execution::judge`).
pub const BASE_JUDGE_SYSTEM_PROMPT: &str = "\
You are sisu's post-verification code judge.
Deterministic checks already passed; verify semantic alignment with the goal, catch hardcoding or stubbed edge cases, and approve cleanly when intent is met.";

/// Capability tier controlling prompt strictness and conciseness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptTier {
    /// Small/local models (e.g. 3B-14B quantized local models): strict raw-JSON-only
    /// discipline, zero prose/fences, explicit local-vs-imported symbol separation.
    CompactLocal,
    /// Standard mid-size/cloud models: crisp imperative rules with balanced brevity.
    Standard,
    /// Larger reasoning/frontier models: concise core rules without over-constraining reasoning.
    Frontier,
}

/// Model-aware prompt profile derived from a model config/name or registered override.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPromptProfile {
    pub tier: PromptTier,
    pub strict_raw_json_only: bool,
    pub emphasize_local_symbol_separation: bool,
    pub prefer_cohesive_single_file_milestones: bool,
    pub custom_notes: Option<String>,
}

impl Default for ModelPromptProfile {
    fn default() -> Self {
        Self::for_tier(PromptTier::Standard)
    }
}

impl ModelPromptProfile {
    /// Construct the default profile for a capability tier.
    pub fn for_tier(tier: PromptTier) -> Self {
        match tier {
            PromptTier::CompactLocal => Self {
                tier,
                strict_raw_json_only: true,
                emphasize_local_symbol_separation: true,
                prefer_cohesive_single_file_milestones: true,
                custom_notes: None,
            },
            PromptTier::Standard => Self {
                tier,
                strict_raw_json_only: true,
                emphasize_local_symbol_separation: true,
                prefer_cohesive_single_file_milestones: true,
                custom_notes: None,
            },
            PromptTier::Frontier => Self {
                tier,
                strict_raw_json_only: false,
                emphasize_local_symbol_separation: false,
                prefer_cohesive_single_file_milestones: true,
                custom_notes: None,
            },
        }
    }

    /// Infer a prompt profile from `model_source` (e.g. `"local:ollama (...)"`,
    /// `"api:anthropic"`) and `model_name` (e.g. `"qwen2.5-coder:7b"`, `"claude-sonnet-4-6"`).
    pub fn from_model(model_source: &str, model_name: &str) -> Self {
        let src = model_source.trim().to_ascii_lowercase();
        let name = model_name.trim().to_ascii_lowercase();

        let is_local = src.starts_with("local:");
        let param_billions = extract_param_billions(&name);

        if let Some(b) = param_billions {
            if b <= 16 {
                return Self::for_tier(PromptTier::CompactLocal);
            }
            if b >= 30 {
                return Self::for_tier(PromptTier::Frontier);
            }
        }

        let looks_frontier = [
            "opus",
            "sonnet",
            "gpt-5",
            "gpt-4o",
            "o1",
            "o3",
            "o4",
            "gemini-2.5-pro",
            "gemini-2.0-pro",
            "deepseek-r1",
        ]
        .iter()
        .any(|tok| name.contains(tok))
            && !name.contains("mini")
            && !name.contains("nano")
            && !name.contains("lite");

        if looks_frontier {
            return Self::for_tier(PromptTier::Frontier);
        }

        let looks_compact = is_local
            || ["mini", "nano", "tiny", "small", "lite", "haiku", "flash-lite"]
                .iter()
                .any(|tok| name.contains(tok));

        if looks_compact {
            Self::for_tier(PromptTier::CompactLocal)
        } else {
            Self::for_tier(PromptTier::Standard)
        }
    }

    /// Infer a prompt profile directly from a [`ModelConfig`].
    pub fn from_model_config(config: &ModelConfig) -> Self {
        Self::from_model(&config.source.spec_label(), &config.model_name)
    }

    /// Infer a prompt profile directly from a persisted [`WorkspaceSpec`].
    pub fn from_workspace_spec(spec: &WorkspaceSpec) -> Self {
        Self::from_model(&spec.model_source, &spec.model_name)
    }

    /// Attach optional per-model custom prompt notes.
    pub fn with_custom_notes(mut self, notes: impl Into<String>) -> Self {
        let trimmed = notes.into().trim().to_owned();
        self.custom_notes = (!trimmed.is_empty()).then_some(trimmed);
        self
    }

    /// Concise output-discipline sentence for JSON phases (`Plan`, `Judge`).
    pub fn json_output_rule(&self) -> &'static str {
        if self.strict_raw_json_only {
            "Output ONLY a single raw valid JSON object matching the schema. Do NOT output prose, explanations, or markdown code fences (```)."
        } else {
            "Return ONLY a single valid JSON object matching the schema with no surrounding prose."
        }
    }

    /// Concise output-discipline sentence for raw code edit phases (`Build`, `Repair`,
    /// `JudgeRevision`) using explicit `<<<FILE: ...>>>` ... `<<<END_FILE>>>` blocks
    /// instead of JSON-escaped strings.
    pub fn file_block_output_rule(&self) -> &'static str {
        if self.strict_raw_json_only {
            "Output ONLY raw file contents wrapped in <<<FILE: relative/path>>> ... <<<END_FILE>>> blocks (one block per edited file). Write raw code directly—do NOT JSON-escape code, and do NOT output prose or markdown code fences (```)."
        } else {
            "Return complete raw file contents inside <<<FILE: relative/path>>> ... <<<END_FILE>>> blocks (one block per edited file, no JSON escaping or surrounding prose)."
        }
    }
}

/// Extensible profile registry allowing callers to register tailored prompt
/// profiles for specific model prefixes/families without hardcoding model quirks
/// inside `sisu_execution`.
#[derive(Debug, Default, Clone)]
pub struct PromptProfileRegistry {
    overrides: Vec<(String, ModelPromptProfile)>,
}

impl PromptProfileRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a custom [`ModelPromptProfile`] matched case-insensitively when
    /// `model_name` contains or starts with `pattern`.
    pub fn register(
        &mut self,
        model_pattern: impl Into<String>,
        profile: ModelPromptProfile,
    ) -> &mut Self {
        let pat = model_pattern.into().trim().to_ascii_lowercase();
        if !pat.is_empty() {
            self.overrides.push((pat, profile));
        }
        self
    }

    /// Resolve a profile by checking registered overrides first, then falling
    /// back to [`ModelPromptProfile::from_model`].
    pub fn resolve(&self, model_source: &str, model_name: &str) -> ModelPromptProfile {
        let lower = model_name.trim().to_ascii_lowercase();
        if let Some((_, profile)) = self
            .overrides
            .iter()
            .rev()
            .find(|(pat, _)| lower.contains(pat.as_str()))
        {
            return profile.clone();
        }
        ModelPromptProfile::from_model(model_source, model_name)
    }
}

fn extract_param_billions(lower_model: &str) -> Option<u32> {
    let bytes = lower_model.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'b' {
                let after_ok = i + 1 == bytes.len() || !bytes[i + 1].is_ascii_alphabetic();
                let before_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
                if before_ok && after_ok {
                    if let Ok(val) = lower_model[start..i].parse::<f32>() {
                        if val >= 0.5 && val <= 1000.0 {
                            return Some(val.round() as u32);
                        }
                    }
                }
            }
        } else {
            i += 1;
        }
    }
    None
}

/// Returns language-specific environment guidance for the system prompt.
pub fn language_prompt(language: Language) -> &'static str {
    match language {
        Language::Python => {
            "Language: Python. Use the project's isolated .venv for installs, script runs, and pytest verification."
        }
        Language::TypeScript => {
            "Language: TypeScript. Use local npm/node_modules (npx tsc --noEmit, npm test) for installs and checks."
        }
        Language::Rust => {
            "Language: Rust. Use cargo (cargo check, cargo test) scoped to the project's Cargo.toml and local target."
        }
    }
}

/// Returns the mode-specific system instruction block.
pub fn mode_prompt(mode: ExecutionMode) -> &'static str {
    match mode {
        ExecutionMode::Build => BUILD_MODE_PROMPT,
        ExecutionMode::Plan => PLAN_MODE_PROMPT,
    }
}

/// Builds the full system prompt (preamble) passed to the `rig` agent.
pub fn build_system_prompt(mode: ExecutionMode, language: Language) -> String {
    format!(
        "{BASE_SYSTEM_PROMPT}\n\n{}\n\n{}",
        mode_prompt(mode),
        language_prompt(language)
    )
}

/// Builds the full system prompt including the selected framework/version and its
/// local shard identifier when a framework is configured.
pub fn build_system_prompt_with_framework(
    mode: ExecutionMode,
    language: Language,
    framework: Option<&FrameworkSpec>,
) -> String {
    let base = build_system_prompt(mode, language);
    match framework {
        Some(fw) => format!(
            "{base}\n\nFramework: {} {} (shard: {}). Rely on local shard knowledge and verified APIs for this version rather than guessing.",
            fw.name,
            fw.version,
            fw.shard_id(language)
        ),
        None => base,
    }
}

/// Builds a model-aware system prompt combining base, mode, language, optional
/// framework, and profile-specific discipline.
///
/// For compact local models in `Build` mode (where the shared agent runs Plan,
/// Build, and Repair phases with different output contracts), the system prompt
/// avoids contradicting Build/Repair's `<<<FILE: ...>>>` contract with a global
/// JSON-only rule and instead defers strictly to each phase prompt's format.
pub fn build_system_prompt_for_profile(
    mode: ExecutionMode,
    language: Language,
    framework: Option<&FrameworkSpec>,
    profile: &ModelPromptProfile,
) -> String {
    let mut out = build_system_prompt_with_framework(mode, language, framework);
    if profile.tier == PromptTier::CompactLocal {
        out.push_str("\n\n");
        match mode {
            ExecutionMode::Plan => out.push_str(profile.json_output_rule()),
            ExecutionMode::Build => out.push_str(
                "Follow the exact output format specified in each phase prompt strictly, with no extra prose or commentary.",
            ),
        }
    }
    if let Some(notes) = profile.custom_notes.as_deref() {
        out.push_str("\n\n");
        out.push_str(notes);
    }
    out
}

/// Shared Plan-phase framing & strictness rules consumed by `sisu_execution::plan`.
pub fn plan_phase_guidance(profile: &ModelPromptProfile, max_milestones: usize) -> String {
    let mut rules = vec![
        format!("Create an ordered, bounded plan with 1 to {max_milestones} milestones."),
        "Group cohesive changes to the same file into a SINGLE milestone; never split edits to one file across multiple milestones when one verification suite checks them.".to_owned(),
        "NEVER place locked paths (tests/, .sisu/, .git/) in target_files.".to_owned(),
    ];

    if profile.emphasize_local_symbol_separation {
        rules.push(
            "expected_symbols MUST list ONLY symbols locally declared or modified inside target_files (classes, functions, structs, enums, methods). NEVER list imported symbols, external library types/helpers, or empty lists."
                .to_owned(),
        );
    } else {
        rules.push(
            "expected_symbols must list non-empty locally declared symbols in target_files (never imports)."
                .to_owned(),
        );
    }

    rules.push(
        "Reference ONLY index_id values shown in the shard metadata list below; never invent IDs."
            .to_owned(),
    );
    rules.push(profile.json_output_rule().to_owned());

    format!(
        "{PLAN_MODE_PROMPT}\nPlan rules:\n{}",
        rules
            .into_iter()
            .enumerate()
            .map(|(i, r)| format!("{}. {r}", i + 1))
            .collect::<Vec<_>>()
            .join("\n")
    )
}

/// Shared 1-shot re-plan correction framing when the deterministic plan gate rejects a plan.
pub fn replan_correction_guidance(
    profile: &ModelPromptProfile,
    violations: &[String],
) -> String {
    let bullet_list = violations
        .iter()
        .map(|v| format!("- {v}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "Your previous milestone plan was REJECTED by the deterministic plan gate:\n{bullet_list}\n\nFix every violation above. Keep cohesive single-file work in one milestone, exclude locked paths from target_files, and put ONLY locally declared symbols (never imports) in expected_symbols.\n{}",
        profile.json_output_rule()
    )
}

/// Shared Build-phase framing & output discipline consumed by `sisu_execution::build`.
pub fn build_phase_guidance(profile: &ModelPromptProfile) -> String {
    let mut rules = vec![
        "Implement every locally declared symbol in expected_symbols with complete non-stub logic (NO pass, ..., todo!(), unimplemented!(), or empty bodies).".to_owned(),
        "Edit ONLY permitted target_files and NEVER modify locked_paths.".to_owned(),
        "Preserve existing public declarations unless the goal asks to change them; ground APIs strictly in the provided shard snippets.".to_owned(),
        "Return complete file contents for each edited path.".to_owned(),
        profile.file_block_output_rule().to_owned(),
    ];
    if let Some(notes) = profile.custom_notes.as_deref() {
        rules.push(notes.to_owned());
    }
    format!(
        "{BUILD_MODE_PROMPT}\nBuild rules:\n{}",
        rules
            .into_iter()
            .enumerate()
            .map(|(i, r)| format!("{}. {r}", i + 1))
            .collect::<Vec<_>>()
            .join("\n")
    )
}

/// Shared Repair-phase framing consumed by `sisu_execution::repair`.
pub fn repair_phase_guidance(
    profile: &ModelPromptProfile,
    attempt: u32,
    max_retries: u32,
) -> String {
    format!(
        "Mode: REPAIR (attempt {attempt}/{max_retries}).\nFix the reported failure in the complete target file while preserving the original goal and all required local public declarations.\nUse the highlighted AST focus region and shard snippets to guide the fix, return complete updated file contents (never partial fragments), and do NOT repeat a failed patch.\n{}",
        profile.file_block_output_rule()
    )
}

/// Shared anti-repeat and strategy-shift guidance appended to Repair prompts
/// whenever a retry follows a previously failed patch, a rejected duplicate
/// patch hash, or a repeated error signature.
///
/// Language- and framework-agnostic; returns an empty string when there is no
/// prior failed history to surface.
pub fn repair_retry_strategy_guidance(
    profile: &ModelPromptProfile,
    repeated_duplicate: bool,
    repeated_same_error: bool,
    failed_hashes: &[String],
    prior_failures: &[String],
) -> String {
    if !repeated_duplicate
        && !repeated_same_error
        && failed_hashes.is_empty()
        && prior_failures.is_empty()
    {
        return String::new();
    }

    let mut lines = vec!["ANTI-REPEAT & STRATEGY-SHIFT GUIDANCE:".to_owned()];

    if repeated_duplicate {
        lines.push(
            "- DUPLICATE REJECTED: Your previous edit matched an already-failed patch hash and was skipped. You MUST produce a concrete, structurally different code change rather than re-emitting an identical or trivially reformatted file."
                .to_owned(),
        );
    }
    if repeated_same_error {
        lines.push(
            "- SAME ERROR REPEATED: Consecutive attempts hit the same failure signature. Abandon the failing approach and change strategy based on the exact diagnostics and shard snippets."
                .to_owned(),
        );
    }

    lines.push(
        "- Make a concrete, non-duplicate code edit that directly resolves the root cause of the reported failure."
            .to_owned(),
    );
    lines.push(
        "- Preserve callable API contracts and signatures: do NOT turn callable methods or functions into non-callable descriptors, properties, or plain attributes, and do NOT drop required public symbols or fields."
            .to_owned(),
    );

    if !failed_hashes.is_empty() {
        // Show up to the 6 most recent failed hashes so prompt size remains bounded.
        let start = failed_hashes.len().saturating_sub(6);
        let recent = &failed_hashes[start..];
        lines.push(format!(
            "- Previously failed patch hashes (DO NOT repeat these exact outputs): {}",
            recent.join(", ")
        ));
    }

    if !prior_failures.is_empty() {
        lines.push("- Prior failed attempts & gate errors:".to_owned());
        for entry in prior_failures {
            lines.push(format!("  * {entry}"));
        }
    }

    if profile.tier == PromptTier::CompactLocal {
        lines.push(
            "- Double-check that your new file differs meaningfully from the current failing file shown below before finishing."
                .to_owned(),
        );
    }

    lines.join("\n")
}

/// Format concrete, language-agnostic error anchors (error type/code, location,
/// message, and referenced symbols/identifiers) as a prominent Repair prompt
/// section giving the model a direct fix target.
pub fn format_repair_error_anchors(anchor_lines: &[String]) -> String {
    if anchor_lines.is_empty() {
        return String::new();
    }
    let mut out = String::from("TARGETED FAILURE ANCHORS (FIX THESE DIRECTLY):");
    for line in anchor_lines {
        out.push('\n');
        out.push_str(line);
    }
    out
}

/// Build the dedicated Judge system prompt from [`BASE_JUDGE_SYSTEM_PROMPT`],
/// model profile discipline, and optional user-defined judge criteria.
pub fn build_judge_system_prompt(
    profile: &ModelPromptProfile,
    user_prompt: Option<&str>,
) -> String {
    let mut out = format!("{BASE_JUDGE_SYSTEM_PROMPT}\n{}", profile.json_output_rule());
    if let Some(extra) = user_prompt.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str("\n\nAdditional user judge instructions:\n");
        out.push_str(extra);
    }
    out
}

/// Shared Judge-review prompt framing consumed by `sisu_execution::judge`.
pub fn judge_review_guidance(
    profile: &ModelPromptProfile,
    user_prompt: Option<&str>,
) -> String {
    build_judge_system_prompt(profile, user_prompt)
}

/// Shared Judge bounded-revision framing consumed by `sisu_execution::judge`.
pub fn judge_revision_guidance(profile: &ModelPromptProfile) -> String {
    format!(
        "Mode: JUDGE REVISION (single bounded pass).\nResolve the judge's issues in complete file replacements while keeping all verification checks and local expected_symbols passing.\n{}",
        profile.file_block_output_rule()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_prompt_combines_base_mode_and_language() {
        let prompt = build_system_prompt(ExecutionMode::Build, Language::Python);
        assert!(prompt.contains("sisu"));
        assert!(prompt.contains("Mode: BUILD."));
        assert!(prompt.contains(".venv"));
        assert!(prompt.contains("pytest"));
    }

    #[test]
    fn system_prompt_includes_framework_and_shard_id_when_selected() {
        let fw = FrameworkSpec::new("valkit", "2.14.4").unwrap();
        let prompt =
            build_system_prompt_with_framework(ExecutionMode::Build, Language::Python, Some(&fw));
        assert!(prompt.contains("Framework: valkit 2.14"));
        assert!(prompt.contains("python_valkit_2_14"));
    }

    #[test]
    fn adapts_prompt_profile_by_model_tier_and_registry_override() {
        let local_7b = ModelPromptProfile::from_model("local:ollama", "qwen2.5-coder:7b");
        assert_eq!(local_7b.tier, PromptTier::CompactLocal);
        assert!(local_7b.strict_raw_json_only);
        assert!(local_7b.emphasize_local_symbol_separation);
        assert!(plan_phase_guidance(&local_7b, 4).contains("NEVER list imported symbols"));
        assert!(plan_phase_guidance(&local_7b, 4).contains("markdown code fences"));

        let frontier = ModelPromptProfile::from_model("api:anthropic", "claude-sonnet-4-6");
        assert_eq!(frontier.tier, PromptTier::Frontier);
        assert!(!frontier.strict_raw_json_only);

        let mut registry = PromptProfileRegistry::new();
        registry.register(
            "custom-coder",
            ModelPromptProfile::for_tier(PromptTier::CompactLocal)
                .with_custom_notes("Always keep imports sorted."),
        );
        let resolved = registry.resolve("api:openai", "custom-coder-v2");
        assert_eq!(resolved.tier, PromptTier::CompactLocal);
        assert_eq!(
            resolved.custom_notes.as_deref(),
            Some("Always keep imports sorted.")
        );
        assert!(build_phase_guidance(&resolved).contains("Always keep imports sorted."));
    }

    #[test]
    fn judge_prompt_composes_base_and_optional_user_criteria() {
        let profile = ModelPromptProfile::for_tier(PromptTier::CompactLocal);
        let judge_sys = build_judge_system_prompt(&profile, Some("Check edge cases."));
        assert!(judge_sys.contains(BASE_JUDGE_SYSTEM_PROMPT));
        assert!(judge_sys.contains("Check edge cases."));
        assert!(judge_sys.contains("raw valid JSON"));
    }

    #[test]
    fn compact_local_system_prompt_does_not_contradict_build_file_block_format() {
        let profile = ModelPromptProfile::for_tier(PromptTier::CompactLocal);
        let build_sys =
            build_system_prompt_for_profile(ExecutionMode::Build, Language::Python, None, &profile);
        assert!(
            !build_sys.contains("raw valid JSON"),
            "Build system preamble must not contradict <<<FILE: ...>>> phase prompts"
        );
        assert!(build_sys.contains("exact output format specified in each phase prompt"));

        let plan_sys =
            build_system_prompt_for_profile(ExecutionMode::Plan, Language::Python, None, &profile);
        assert!(plan_sys.contains("raw valid JSON"));

        let build_guidance = build_phase_guidance(&profile);
        assert!(build_guidance.contains("<<<FILE:"));
        assert!(build_guidance.contains("<<<END_FILE>>>"));
        assert!(!build_guidance.contains("\"edits\""));

        let repair_guidance = repair_phase_guidance(&profile, 1, 3);
        assert!(repair_guidance.contains("<<<FILE:"));
        assert!(repair_guidance.contains("<<<END_FILE>>>"));
        assert!(!repair_guidance.contains("\"edits\""));
    }

    #[test]
    fn repair_retry_strategy_guidance_surfaces_duplicates_same_error_and_failed_hashes() {
        let profile = ModelPromptProfile::for_tier(PromptTier::CompactLocal);
        assert!(
            repair_retry_strategy_guidance(&profile, false, false, &[], &[]).is_empty()
        );

        let hashes = vec!["aaaa1111bbbb2222".to_owned(), "cccc3333dddd4444".to_owned()];
        let failures = vec![
            "Attempt 1 [CHECKER hash aaaa1111bbbb]: TypeError: 'dict' object is not callable"
                .to_owned(),
            "Attempt 2 [DUPLICATE hash aaaa1111bbbb]: Duplicate patch hash aaaa1111bbbb2222"
                .to_owned(),
        ];
        let guidance =
            repair_retry_strategy_guidance(&profile, true, true, &hashes, &failures);

        assert!(guidance.contains("ANTI-REPEAT & STRATEGY-SHIFT GUIDANCE:"));
        assert!(guidance.contains("DUPLICATE REJECTED"));
        assert!(guidance.contains("SAME ERROR REPEATED"));
        assert!(guidance.contains("non-callable descriptors, properties"));
        assert!(guidance.contains("aaaa1111bbbb2222"));
        assert!(guidance.contains("cccc3333dddd4444"));
        assert!(guidance.contains("TypeError: 'dict' object is not callable"));
    }
}
