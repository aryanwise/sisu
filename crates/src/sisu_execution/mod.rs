pub mod ast;
pub mod build;
pub mod checker;
pub mod judge;
pub mod plan;
mod progress;
pub mod repair;

use std::future::Future;
use std::path::{Component, Path};
use std::pin::Pin;
use std::sync::atomic::AtomicBool;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::sisu_execution::ast::{inspect_file_symbols, inspect_imported_symbols};
use crate::sisu_execution::build::{BuildExecutor, BuildOutcome, VerifiedWorkspaceContext};
use crate::sisu_execution::checker::{CheckReport, MilestoneChecker, MilestoneGateFailure};
use crate::sisu_execution::judge::{JudgeConfig, JudgeOutcome, MilestoneJudge};
use crate::sisu_execution::plan::{MilestonePlan, PlanConfig, PlanGenerator, PlannedMilestone};
use crate::sisu_execution::repair::{RepairConfig, RepairLoop, RepairOutcome};
use crate::sisu_search::{SearchFilter, SisuSearchEngine};
use crate::sisu_specs::language_config::LanguageConfig;
use crate::sisu_specs::models_config::{ApiProvider, LocalProvider, ModelConfig, ModelSource};
pub use crate::sisu_specs::prompts::{
    FILE_BLOCK_END, FILE_BLOCK_START_PREFIX, FILE_BLOCK_SUFFIX,
};
use crate::sisu_specs::shadow_git::ShadowGit;
use crate::sisu_specs::shards::{list_unpacked_shards, normalize_shard_id};
use crate::sisu_specs::sisu_home::SisuHome;
use crate::sisu_specs::workspace_state::{
    WorkspaceSpec, WorkspaceState, load_workspace_spec, load_workspace_state, save_workspace_state,
};
use crate::sisu_specs::SisuSpec;

pub use progress::{ExecutionCancelled, ExecutionEvent};
use progress::RunProgress;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Execution stage driving per-phase default output token caps and structured JSON schemas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionPhase {
    Plan,
    Build,
    Repair,
    Judge,
    JudgeRevision,
}

impl ExecutionPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Build => "build",
            Self::Repair => "repair",
            Self::Judge => "judge",
            Self::JudgeRevision => "judge_revision",
        }
    }

    /// Bounded default `max_tokens` applied when the user did not set `--max-tokens`.
    /// Prevents small local models from runaway multi-thousand-token loops while
    /// leaving ample room for whole-file JSON edits without mid-JSON truncation.
    pub fn default_max_tokens(self) -> u64 {
        match self {
            Self::Plan => 768,
            Self::Build => 2048,
            Self::Repair => 2048,
            Self::Judge => 512,
            Self::JudgeRevision => 2048,
        }
    }

    /// Strict JSON Schema describing this phase's required response object for
    /// providers supporting native structured JSON output (e.g. Ollama / OpenAI-compatible).
    pub fn response_json_schema(self) -> (&'static str, serde_json::Value) {
        match self {
            Self::Plan => (
                "sisu_milestone_plan",
                serde_json::json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["milestones"],
                    "properties": {
                        "milestones": {
                            "type": "array",
                            "minItems": 1,
                            "items": {
                                "type": "object",
                                "additionalProperties": false,
                                "required": [
                                    "id",
                                    "title",
                                    "description",
                                    "target_files",
                                    "expected_symbols",
                                    "shard_index_ids"
                                ],
                                "properties": {
                                    "id": { "type": "string" },
                                    "title": { "type": "string" },
                                    "description": { "type": "string" },
                                    "target_files": {
                                        "type": "array",
                                        "minItems": 1,
                                        "items": { "type": "string" }
                                    },
                                    "expected_symbols": {
                                        "type": "array",
                                        "minItems": 1,
                                        "items": { "type": "string" }
                                    },
                                    "shard_index_ids": {
                                        "type": "array",
                                        "items": { "type": "string" }
                                    }
                                }
                            }
                        }
                    }
                }),
            ),
            Self::Build | Self::Repair | Self::JudgeRevision => (
                "sisu_file_edit_batch",
                serde_json::json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["edits"],
                    "properties": {
                        "edits": {
                            "type": "array",
                            "minItems": 1,
                            "items": {
                                "type": "object",
                                "additionalProperties": false,
                                "required": ["path", "content"],
                                "properties": {
                                    "path": { "type": "string" },
                                    "content": { "type": "string" }
                                }
                            }
                        }
                    }
                }),
            ),
            Self::Judge => (
                "sisu_judge_verdict",
                serde_json::json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["approved", "issues", "suggested_revision"],
                    "properties": {
                        "approved": { "type": "boolean" },
                        "issues": {
                            "type": "array",
                            "items": { "type": "string" }
                        },
                        "suggested_revision": {
                            "type": ["string", "null"]
                        }
                    }
                }),
            ),
        }
    }
}

/// Small non-zero temperature applied during `Repair` attempts when the base
/// model temperature is configured as `0.0` (greedy decoding), helping break
/// repeated-token loops while leaving `Plan`, `Build`, `Judge`, and explicit
/// non-zero temperatures unchanged.
pub const DEFAULT_REPAIR_ZERO_TEMP_NUDGE: f64 = 0.25;

/// Per-call completion options passed from `sisu_execution` phases into [`ExecutionLlm`].
#[derive(Debug, Clone, Default)]
pub struct LlmRequestOptions {
    pub phase: Option<ExecutionPhase>,
    pub max_tokens_override: Option<u64>,
    pub temperature_override: Option<f64>,
    pub structured_json: bool,
}

impl LlmRequestOptions {
    /// Build phase-appropriate completion options.
    ///
    /// - `Plan` and `Judge` return compact structured JSON -> `structured_json = true`.
    /// - `Build`, `Repair`, and `JudgeRevision` request raw code in `<<<FILE: ...>>>`
    ///   delimited blocks (with JSON fallback on the same response) -> `structured_json = false`
    ///   so local Ollama/OpenAI-compat JSON grammars never force JSON-escaped code strings.
    pub fn for_phase(phase: ExecutionPhase) -> Self {
        let structured_json = matches!(phase, ExecutionPhase::Plan | ExecutionPhase::Judge);
        Self {
            phase: Some(phase),
            max_tokens_override: None,
            temperature_override: None,
            structured_json,
        }
    }
}

/// Model-agnostic completion interface implemented by [`RigLlmClient`] (wrapping
/// `rig::Agent`) and deterministic scripted clients in tests.
pub trait ExecutionLlm: Send + Sync {
    fn complete<'a>(&'a self, prompt: &'a str) -> BoxFuture<'a, Result<String>>;

    /// Phase-aware completion carrying per-phase default `max_tokens` and
    /// provider structured-JSON hints. Defaults to [`Self::complete`].
    fn complete_with_options<'a>(
        &'a self,
        prompt: &'a str,
        _options: LlmRequestOptions,
    ) -> BoxFuture<'a, Result<String>> {
        self.complete(prompt)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StructuredOutputWire {
    /// Native Ollama `/api/chat`: top-level `"format": <json_schema | "json">`.
    OllamaNativeFormat,
    /// OpenAI-compatible `/v1/chat/completions`: `"response_format": {"type": "json_schema", ...}`.
    OpenAiResponseFormat,
    /// Broadly-compatible OpenAI JSON mode (`"response_format": {"type": "json_object"}`) for
    /// Groq and remote OpenAI-compatible gateways where not all models accept `strict: true` schemas.
    OpenAiJsonObject,
    /// Do not inject extra structured-output request parameters.
    None,
}

/// Concrete [`ExecutionLlm`] adapter backed by a configured `rig::Agent`.
pub struct RigLlmClient {
    agent: rig::Agent,
    user_temperature: Option<f64>,
    user_max_tokens: Option<u64>,
    ollama_num_ctx: Option<u32>,
    structured_output_wire: StructuredOutputWire,
}

impl RigLlmClient {
    pub fn new(agent: rig::Agent) -> Self {
        Self {
            agent,
            user_temperature: None,
            user_max_tokens: None,
            ollama_num_ctx: None,
            structured_output_wire: StructuredOutputWire::None,
        }
    }

    pub fn from_spec(spec: &SisuSpec, home: &SisuHome) -> Result<Self> {
        let agent = spec.build_agent_with_home(home)?;
        Ok(Self {
            agent,
            user_temperature: spec.model.temperature,
            user_max_tokens: spec.model.max_tokens,
            ollama_num_ctx: spec.model.effective_ollama_num_ctx(),
            structured_output_wire: structured_output_wire_for_source(&spec.model.source),
        })
    }

    pub fn from_model_config(
        model: &ModelConfig,
        system_prompt: &str,
        home: &SisuHome,
    ) -> Result<Self> {
        let agent = model.build_agent_with_home(system_prompt, home)?;
        Ok(Self {
            agent,
            user_temperature: model.temperature,
            user_max_tokens: model.max_tokens,
            ollama_num_ctx: model.effective_ollama_num_ctx(),
            structured_output_wire: structured_output_wire_for_source(&model.source),
        })
    }

    /// Configured Ollama `options.num_ctx` context window headroom (`Some(8192)` by
    /// default for local Ollama; `None` for non-Ollama providers).
    pub fn ollama_num_ctx(&self) -> Option<u32> {
        self.ollama_num_ctx
    }

    /// Resolve effective sampling temperature for a request:
    /// - Explicit per-call `temperature_override` wins.
    /// - During `ExecutionPhase::Repair`, if the configured base temperature is
    ///   `0.0`, apply a small nudge ([`DEFAULT_REPAIR_ZERO_TEMP_NUDGE`] = `0.25`)
    ///   to break greedy repetition loops across retries.
    /// - `Plan`, `Build`, `Judge`, `JudgeRevision`, and explicit non-zero
    ///   temperatures remain unchanged.
    pub fn effective_temperature(&self, options: &LlmRequestOptions) -> Option<f64> {
        if let Some(explicit) = options.temperature_override {
            return Some(explicit);
        }
        match (options.phase, self.user_temperature) {
            (Some(ExecutionPhase::Repair), Some(t)) if t == 0.0 => {
                Some(DEFAULT_REPAIR_ZERO_TEMP_NUDGE)
            }
            (_, base) => base,
        }
    }

    /// Resolve effective `max_tokens` for a request: explicit override -> user
    /// configured `--max-tokens` -> per-phase safe default.
    pub fn effective_max_tokens(&self, options: &LlmRequestOptions) -> Option<u64> {
        options
            .max_tokens_override
            .or(self.user_max_tokens)
            .or_else(|| options.phase.map(ExecutionPhase::default_max_tokens))
    }

    /// Build the provider-specific structured-output parameter (`("format", schema)`
    /// for native Ollama `/api/chat`, or `("response_format", ...)` for OpenAI-compatible
    /// endpoints) ONLY when `options.structured_json` is enabled (i.e. `Plan` & `Judge`).
    pub fn structured_output_param(
        &self,
        options: &LlmRequestOptions,
    ) -> Option<(&'static str, serde_json::Value)> {
        if !options.structured_json {
            return None;
        }
        match self.structured_output_wire {
            StructuredOutputWire::OllamaNativeFormat => match options.phase {
                Some(phase) => {
                    let (_name, schema) = phase.response_json_schema();
                    Some(("format", schema))
                }
                None => Some(("format", serde_json::Value::String("json".to_owned()))),
            },
            StructuredOutputWire::OpenAiResponseFormat => match options.phase {
                Some(phase) => {
                    let (name, schema) = phase.response_json_schema();
                    Some((
                        "response_format",
                        serde_json::json!({
                            "type": "json_schema",
                            "json_schema": {
                                "name": name,
                                "strict": true,
                                "schema": schema
                            }
                        }),
                    ))
                }
                None => Some((
                    "response_format",
                    serde_json::json!({ "type": "json_object" }),
                )),
            },
            StructuredOutputWire::OpenAiJsonObject => Some((
                "response_format",
                serde_json::json!({ "type": "json_object" }),
            )),
            StructuredOutputWire::None => None,
        }
    }

    /// Convenience accessor returning the structured-output JSON value (if any).
    pub fn response_format_param(&self, options: &LlmRequestOptions) -> Option<serde_json::Value> {
        self.structured_output_param(options).map(|(_, v)| v)
    }
}

fn structured_output_wire_for_source(source: &ModelSource) -> StructuredOutputWire {
    match source {
        ModelSource::Local {
            provider: LocalProvider::Ollama,
            ..
        } => StructuredOutputWire::OllamaNativeFormat,
        ModelSource::Local {
            provider: LocalProvider::LlamaCpp | LocalProvider::OpenAiCompat,
            ..
        }
        | ModelSource::Api {
            provider: ApiProvider::OpenRouter,
            ..
        } => StructuredOutputWire::OpenAiResponseFormat,
        ModelSource::Api {
            provider: ApiProvider::Groq | ApiProvider::OpenAiCompat,
            ..
        } => StructuredOutputWire::OpenAiJsonObject,
        ModelSource::Api { .. } => StructuredOutputWire::None,
    }
}

impl ExecutionLlm for RigLlmClient {
    fn complete<'a>(&'a self, prompt: &'a str) -> BoxFuture<'a, Result<String>> {
        self.complete_with_options(prompt, LlmRequestOptions::default())
    }

    fn complete_with_options<'a>(
        &'a self,
        prompt: &'a str,
        options: LlmRequestOptions,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            let mut runner = self.agent.prompt(prompt);
            if let Some(temp) = self.effective_temperature(&options) {
                runner = runner.temperature(temp);
            }
            if let Some(max_tokens) = self.effective_max_tokens(&options) {
                runner = runner.max_tokens(max_tokens);
            }
            if let Some((key, value)) = self.structured_output_param(&options) {
                let mut params = serde_json::Map::new();
                params.insert(key.to_owned(), value);
                runner = runner.merge_additional_params(params);
            }
            let response = runner
                .await
                .map_err(|err| anyhow::anyhow!("rig agent completion failed: {err}"))?;
            Ok(response.output().to_owned())
        })
    }
}

/// Number of leading and trailing characters shown in bounded raw-response failure previews.
pub const RAW_PREVIEW_EDGE_CHARS: usize = 300;

/// Format a bounded, UTF-8-safe, single-line preview of a raw LLM response
/// (exact byte length plus first ~300 and last ~300 characters) for error messages
/// and `.sisu/state.toml` diagnostics so parse failures are never opaque.
pub fn format_raw_response_preview(raw: &str) -> String {
    let byte_len = raw.len();
    let total_chars = raw.chars().count();
    let sanitize = |s: &str| -> String {
        let mut out = String::with_capacity(s.len());
        for ch in s.chars() {
            match ch {
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if c.is_control() => out.push(' '),
                c => out.push(c),
            }
        }
        out
    };

    if total_chars == 0 {
        return "raw response (0 bytes): <empty>".to_owned();
    }
    if total_chars <= RAW_PREVIEW_EDGE_CHARS * 2 {
        return format!("raw response ({byte_len} bytes): \"{}\"", sanitize(raw));
    }

    let head: String = raw.chars().take(RAW_PREVIEW_EDGE_CHARS).collect();
    let tail_start_char = total_chars.saturating_sub(RAW_PREVIEW_EDGE_CHARS);
    let tail: String = raw.chars().skip(tail_start_char).collect();
    let omitted = total_chars.saturating_sub(RAW_PREVIEW_EDGE_CHARS * 2);

    format!(
        "raw response ({byte_len} bytes): head=\"{}\" ... [omitted {omitted} chars] ... tail=\"{}\"",
        sanitize(&head),
        sanitize(&tail)
    )
}

/// A single full-file edit returned by the LLM in Build, Repair, or Judge Revision stages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEdit {
    pub path: String,
    pub content: String,
}

#[derive(Debug, Deserialize)]
struct EditBatchPayload {
    edits: Vec<FileEdit>,
}

/// Extract a JSON object from raw LLM output:
/// 1. Parse raw trimmed JSON directly first (so docstrings/comments containing
///    triple backticks inside valid JSON never break extraction).
/// 2. Fall back to fenced ```` ```json ... ``` ```` markdown blocks.
/// 3. Fall back to scanning the first valid JSON object starting at `{`, or
///    outermost `{ ... }`.
pub fn extract_json_block(raw: &str) -> Result<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!(
            "LLM returned empty response where JSON was expected ({})",
            format_raw_response_preview(raw)
        );
    }

    // 1. Raw JSON first.
    if trimmed.starts_with('{') && serde_json::from_str::<serde_json::Value>(trimmed).is_ok() {
        return Ok(trimmed);
    }

    // 2. Scan fenced markdown code blocks for a valid JSON object.
    let mut scan = trimmed;
    while let Some(fence_start) = scan.find("```") {
        let after_ticks = &scan[fence_start + 3..];
        let after_lang = match after_ticks.find('\n') {
            Some(nl) => &after_ticks[nl + 1..],
            None => break,
        };
        let Some(fence_end) = after_lang.find("```") else {
            break;
        };
        let inside = after_lang[..fence_end].trim();
        if inside.starts_with('{') && serde_json::from_str::<serde_json::Value>(inside).is_ok() {
            return Ok(inside);
        }
        scan = &after_lang[fence_end + 3..];
    }

    // 3. Scan from each `{` using serde_json's streaming deserializer to capture
    //    the first complete, balanced JSON object embedded inside prose.
    for (start, ch) in trimmed.char_indices() {
        if ch != '{' {
            continue;
        }
        let candidate = &trimmed[start..];
        let mut stream =
            serde_json::Deserializer::from_str(candidate).into_iter::<serde_json::Value>();
        if let Some(Ok(_)) = stream.next() {
            let consumed = stream.byte_offset();
            if consumed > 0 {
                return Ok(&candidate[..consumed]);
            }
        }
    }

    // 4. Last-resort slice from outermost `{ ... }` so downstream serde errors report
    //    the exact malformed JSON field rather than hiding it.
    if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}')) {
        if start <= end {
            return Ok(&trimmed[start..=end]);
        }
    }

    bail!(
        "could not locate JSON object in LLM response ({})",
        format_raw_response_preview(raw)
    )
}

/// Try to parse a `<<<FILE: path/to/file>>>` opening marker line, returning the
/// trimmed relative path inside the marker (stripping accidental quotes/backticks).
fn parse_file_block_header_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    let rest = trimmed.strip_prefix(FILE_BLOCK_START_PREFIX)?;
    let inner = rest.strip_suffix(FILE_BLOCK_SUFFIX)?;
    let path = inner
        .trim()
        .trim_matches(|c| matches!(c, '"' | '\'' | '`'))
        .trim();
    Some(path.to_owned())
}

/// If a model accidentally wrapped a delimited file block's entire body in a single
/// outer markdown code fence (```` ```lang ... ``` ````), unwrap only that single
/// outer fence without touching code that contains embedded triple-backtick docstrings.
fn unwrap_single_outer_code_fence(lines: &[&str]) -> String {
    let first_non_empty = lines.iter().position(|l| !l.trim().is_empty());
    let last_non_empty = lines.iter().rposition(|l| !l.trim().is_empty());

    let slice: &[&str] = match (first_non_empty, last_non_empty) {
        (Some(first), Some(last)) if first < last => {
            let open = lines[first].trim();
            let close = lines[last].trim();
            let has_inner_fence = lines[first + 1..last]
                .iter()
                .any(|l| l.trim_start().starts_with("```"));
            let has_any_later_fence = lines[first + 1..]
                .iter()
                .any(|l| l.trim_start().starts_with("```"));
            let open_lang = open.strip_prefix("```").unwrap_or("").trim();
            let clean_lang_tag = !open_lang.is_empty()
                && open_lang
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '#'));
            if open.starts_with("```") && close == "```" && !has_inner_fence {
                &lines[first + 1..last]
            } else if open.starts_with("```") && clean_lang_tag && !has_any_later_fence {
                &lines[first + 1..]
            } else {
                lines
            }
        }
        _ => lines,
    };

    if slice.is_empty() {
        return String::new();
    }
    let mut out = slice.join("\n");
    out.push('\n');
    out
}

/// Parse explicit delimited raw file blocks:
/// ```text
/// <<<FILE: path/to/file.py>>>
/// <raw code>
/// <<<END_FILE>>>
/// ```
///
/// - Handles multiple files in one response.
/// - Gracefully captures a block running to EOF if `<<<END_FILE>>>` is omitted at
///   the end of output (or if a new `<<<FILE: ...>>>` opens directly).
/// - Returns `Ok(None)` when no `<<<FILE: ...>>>` marker is present so callers can
///   fall back to JSON parsing on the exact same response string.
pub fn parse_delimited_file_blocks(raw: &str) -> Result<Option<Vec<FileEdit>>> {
    let mut edits: Vec<FileEdit> = Vec::new();
    let mut active_path: Option<String> = None;
    let mut active_lines: Vec<&str> = Vec::new();
    let mut saw_any_marker = false;

    for line in raw.lines() {
        if let Some(next_path) = parse_file_block_header_line(line) {
            saw_any_marker = true;
            if next_path.is_empty() {
                bail!(
                    "delimited file block marker had an empty path ({})",
                    format_raw_response_preview(raw)
                );
            }
            // Close previous unclosed block gracefully if a new <<<FILE: ...>>> starts.
            if let Some(prev_path) = active_path.take() {
                edits.push(FileEdit {
                    path: prev_path,
                    content: unwrap_single_outer_code_fence(&active_lines),
                });
                active_lines.clear();
            }
            active_path = Some(next_path);
            continue;
        }

        if line.trim() == FILE_BLOCK_END {
            if let Some(prev_path) = active_path.take() {
                edits.push(FileEdit {
                    path: prev_path,
                    content: unwrap_single_outer_code_fence(&active_lines),
                });
                active_lines.clear();
            }
            continue;
        }

        if active_path.is_some() {
            active_lines.push(line);
        }
    }

    // Gracefully accept a final block running to EOF when `<<<END_FILE>>>` was omitted.
    if let Some(prev_path) = active_path.take() {
        edits.push(FileEdit {
            path: prev_path,
            content: unwrap_single_outer_code_fence(&active_lines),
        });
    }

    if !saw_any_marker {
        return Ok(None);
    }

    Ok(Some(edits))
}

/// Validate whether `candidate` looks like a clean workspace-relative file path
/// (language- and framework-agnostic; rejects prose words, URLs, version strings
/// like `v2.14`, dotted identifiers like `pkg.BaseModel`, and unsafe paths).
fn looks_like_file_path(raw: &str, allow_bare_filename: bool) -> Option<String> {
    let cleaned = raw
        .trim()
        .trim_matches(|c| matches!(c, '`' | '"' | '\'' | '*' | '(' | ')' | '[' | ']' | '<' | '>'))
        .trim_end_matches(|c| matches!(c, ':' | ',' | ';' | '.'))
        .trim();

    if cleaned.is_empty()
        || cleaned.len() > 240
        || cleaned.chars().any(char::is_whitespace)
        || cleaned.contains("://")
        || cleaned.contains('(')
        || cleaned.contains(')')
        || cleaned.contains('{')
        || cleaned.contains('}')
    {
        return None;
    }

    let norm = normalize_rel_path(cleaned).ok()?;
    let has_slash = norm.contains('/');
    let file_name = norm.rsplit('/').next()?;
    if file_name.is_empty() || file_name.starts_with('.') && !file_name[1..].contains('.') {
        return None;
    }

    // Known extensionless build/project filenames.
    if matches!(
        file_name,
        "Makefile" | "Dockerfile" | "Justfile" | "Procfile" | "Brewfile" | "Rakefile"
    ) {
        return Some(norm);
    }

    let (stem, ext) = file_name.rsplit_once('.')?;
    if stem.is_empty() || ext.is_empty() || ext.len() > 8 {
        return None;
    }
    // Require realistic lowercase alphanumeric file extensions with at least one ASCII letter
    // (rejects `v2.14`, `pkg.BaseModel`, `obj.model_dump`, `e.g`).
    let ext_valid = ext
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && ext.chars().any(|c| c.is_ascii_lowercase());
    if !ext_valid {
        return None;
    }

    if !has_slash {
        if !allow_bare_filename {
            return None;
        }
        // For bare filenames (no directory separator), require a 2+ char extension or
        // a known single-letter source extension (`c`, `h`, `m`, `r`, `s`).
        if ext.len() == 1 && !matches!(ext, "c" | "h" | "m" | "r" | "s") {
            return None;
        }
    }

    Some(norm)
}

/// Extract a target file path from a line immediately preceding a markdown code fence,
/// recognizing explicit labels (`File: path/to/file`, `Path: ...`), backticked paths
/// (`` `path/to/file` ``), markdown headings (`### path/to/file`), `--- path ---`,
/// and standalone path lines.
fn extract_path_from_preceding_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Strip common markdown/comment prefixes (`#`, `##`, `//`, `-`, `*`, `>`).
    let stripped = trimmed
        .trim_start_matches(|c| matches!(c, '#' | '>' | '-' | '*' | '/'))
        .trim();

    // 1. Explicit `File:` / `Path:` / `Filename:` / `Target:` label.
    let lower = stripped.to_ascii_lowercase();
    for label in [
        "file path:",
        "filepath:",
        "filename:",
        "file:",
        "path:",
        "target:",
    ] {
        if let Some(after_raw) = lower.strip_prefix(label) {
            let offset = stripped.len() - after_raw.len();
            let rhs = stripped[offset..].trim().trim_start_matches("**").trim();
            // Prefer backticked span right after label, else first whitespace token.
            if let Some(first_bt) = rhs.find('`') {
                if let Some(rel_end) = rhs[first_bt + 1..].find('`') {
                    let span = &rhs[first_bt + 1..first_bt + 1 + rel_end];
                    if let Some(path) = looks_like_file_path(span, true) {
                        return Some(path);
                    }
                }
            }
            if let Some(first_tok) = rhs.split_whitespace().next() {
                if let Some(path) = looks_like_file_path(first_tok, true) {
                    return Some(path);
                }
            }
        }
    }

    // 2. Separator header like `--- src/foo.py ---`.
    if trimmed.starts_with("---") && trimmed.ends_with("---") && trimmed.len() > 6 {
        let mid = trimmed.trim_matches('-').trim();
        if let Some(path) = looks_like_file_path(mid, true) {
            return Some(path);
        }
    }

    // 3. Inline backtick-quoted path(s) on the line (take the last valid path so
    //    `Here is the updated \`src/order_patch.py\`:` resolves cleanly).
    let mut best_backtick: Option<String> = None;
    let mut scan = trimmed;
    while let Some(open) = scan.find('`') {
        let rest = &scan[open + 1..];
        let Some(close) = rest.find('`') else {
            break;
        };
        let span = &rest[..close];
        if let Some(path) = looks_like_file_path(span, true) {
            best_backtick = Some(path);
        }
        scan = &rest[close + 1..];
    }
    if best_backtick.is_some() {
        return best_backtick;
    }

    // 4. Standalone path line (e.g. `src/order_patch.py`, `### src/order_patch.py`, `**src/order_patch.py:**`).
    if !stripped.contains(char::is_whitespace) {
        if let Some(path) = looks_like_file_path(stripped, true) {
            return Some(path);
        }
    }

    None
}

/// Extract a file path embedded directly in a markdown fence info string
/// (e.g. ```` ```python:src/foo.py ````, ```` ```python title="src/foo.py" ````,
/// or ```` ```src/foo.py ````).
fn extract_path_from_fence_info(info: &str) -> Option<String> {
    let trimmed = info.trim();
    if trimmed.is_empty() {
        return None;
    }
    for tok in trimmed.split_whitespace() {
        // `python:src/foo.py`
        if let Some((_lang, rhs)) = tok.split_once(':') {
            if let Some(path) = looks_like_file_path(rhs, true) {
                return Some(path);
            }
        }
        // `title="src/foo.py"` / `file=src/foo.py` / `path=src/foo.py`
        if let Some((k, v)) = tok.split_once('=') {
            if matches!(
                k.to_ascii_lowercase().as_str(),
                "file" | "path" | "title" | "filename"
            ) {
                if let Some(path) = looks_like_file_path(v, true) {
                    return Some(path);
                }
            }
        }
        // Bare path token containing `/` or extension (e.g. `src/foo.py` or `foo.py`).
        if let Some(path) = looks_like_file_path(tok, false) {
            return Some(path);
        }
    }
    None
}

/// Count leading backticks if `line` opens a markdown code fence (3+ backticks,
/// at most 3 spaces of leading indentation).
fn parse_markdown_fence_open(line: &str) -> Option<(usize, usize, &str)> {
    let indent = line.bytes().take_while(|&b| b == b' ').count();
    if indent > 3 {
        return None;
    }
    let after_indent = &line[indent..];
    let ticks = after_indent.bytes().take_while(|&b| b == b'`').count();
    if ticks < 3 {
        return None;
    }
    let info = after_indent[ticks..].trim();
    // Backtick fence info strings cannot contain backticks (CommonMark rule; avoids
    // matching inline ```` ```foo``` ```` on a single line).
    if info.contains('`') {
        return None;
    }
    Some((indent, ticks, info))
}

fn is_markdown_fence_close(line: &str, open_indent: usize, open_ticks: usize) -> bool {
    let indent = line.bytes().take_while(|&b| b == b' ').count();
    if indent > open_indent {
        return false;
    }
    let trimmed = line[indent..].trim_end();
    let ticks = trimmed.bytes().take_while(|&b| b == b'`').count();
    ticks >= open_ticks && ticks == trimmed.len()
}

/// Secondary pass: extract raw file edits from standard markdown code fences
/// (` ```<lang> ... ``` `) when preceded on a nearby line (or fence info string)
/// by a clear target file path (e.g. `File: path/to/file` or `` `path/to/file` ``).
///
/// - Preserves indented triple-backtick docstrings inside fenced code.
/// - Gracefully accepts a trailing path-labeled fence running to EOF.
/// - Skips JSON edit payloads (`{"edits": [...]}` or `{"path": "content"}`) so
///   the JSON fallback pass handles them cleanly without hijacking.
pub fn parse_fenced_file_blocks(raw: &str) -> Option<Vec<FileEdit>> {
    let lines: Vec<&str> = raw.lines().collect();
    let mut edits: Vec<FileEdit> = Vec::new();
    let mut i = 0usize;
    let mut last_fence_end: usize = 0;

    while i < lines.len() {
        let Some((open_indent, open_ticks, info)) = parse_markdown_fence_open(lines[i]) else {
            i += 1;
            continue;
        };

        let open_line = i;
        let lang_token = info
            .split(|c: char| c.is_whitespace() || c == ':')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();

        // Find matching closing fence (or EOF).
        let mut close_line = lines.len();
        let mut j = open_line + 1;
        while j < lines.len() {
            if is_markdown_fence_close(lines[j], open_indent, open_ticks) {
                close_line = j;
                break;
            }
            j += 1;
        }

        let body_lines = &lines[open_line + 1..close_line];
        let mut content = if body_lines.is_empty() {
            String::new()
        } else {
            let mut s = body_lines.join("\n");
            s.push('\n');
            s
        };

        // Determine target path from fence info string or up to 3 nearby non-empty preceding lines.
        let mut target_path = extract_path_from_fence_info(info);
        if target_path.is_none() {
            let mut non_empty_checked = 0usize;
            let search_floor = last_fence_end.max(open_line.saturating_sub(5));
            let mut back = open_line;
            while back > search_floor && non_empty_checked < 3 {
                back -= 1;
                let candidate_line = lines[back];
                if candidate_line.trim().is_empty() {
                    continue;
                }
                non_empty_checked += 1;
                if let Some(p) = extract_path_from_preceding_line(candidate_line) {
                    target_path = Some(p);
                    break;
                }
            }
        }

        // Advance past closing fence.
        i = if close_line < lines.len() {
            close_line + 1
        } else {
            lines.len()
        };
        last_fence_end = i;

        // Do not hijack JSON edit payloads (`{"edits": [...]}` or `{"path": "content"}`)
        // wrapped in ```json fences — leave them for Pass 3 (JSON fallback).
        if (lang_token == "json" || lang_token.is_empty())
            && content.trim_start().starts_with('{')
            && parse_json_edit_payload(content.trim()).is_ok()
        {
            continue;
        }

        if let Some(path) = target_path {
            // Trim a single accidental leading blank line only if content is otherwise empty.
            if content.trim().is_empty() {
                content.clear();
            }
            edits.push(FileEdit { path, content });
        }
    }

    if edits.is_empty() {
        None
    } else {
        Some(edits)
    }
}

/// Parse a JSON edit payload supporting BOTH:
/// 1. Standard schema: `{"edits": [{"path": "...", "content": "..."}]}`
/// 2. Direct file-map object: `{"src/foo.py": "<code content>", ...}` (when non-empty
///    and every key looks like a valid relative file path mapped to a string value).
fn parse_json_edit_payload(json_str: &str) -> Result<Vec<FileEdit>> {
    if let Ok(payload) = serde_json::from_str::<EditBatchPayload>(json_str) {
        return Ok(payload.edits);
    }

    let value: serde_json::Value = serde_json::from_str(json_str)
        .context("failed to deserialize JSON edit object from LLM response")?;

    if let Some(map) = value.as_object() {
        if !map.is_empty() {
            let mut mapped_edits = Vec::with_capacity(map.len());
            let mut all_valid_file_entries = true;
            for (k, v) in map {
                let Some(norm_path) = looks_like_file_path(k, true) else {
                    all_valid_file_entries = false;
                    break;
                };
                let Some(content) = v.as_str() else {
                    all_valid_file_entries = false;
                    break;
                };
                mapped_edits.push(FileEdit {
                    path: norm_path,
                    content: content.to_owned(),
                });
            }
            if all_valid_file_entries {
                return Ok(mapped_edits);
            }
        }
    }

    bail!(
        "JSON object matched neither {{\"edits\": [...]}} nor a direct {{\"path\": \"content\"}} file map"
    )
}

/// Multi-pass parser extracting file edits from a single LLM response string
/// (zero extra LLM calls) in Build, Repair, or Judge Revision:
/// 1. **Primary:** `<<<FILE: ...>>>` ... `<<<END_FILE>>>` blocks (including unclosed EOF
///    blocks and safe outer-fence unwrapping without altering internal code/docstrings).
/// 2. **Secondary:** Standard markdown code fences (` ```<lang> `) preceded on a nearby
///    line (or fence header) by a clear target file path (e.g., `File: path/to/file` or
///    `` `path/to/file` ``).
/// 3. **Fallback:** JSON edits supporting both `{"edits": [{"path": ..., "content": ...}]}`
///    and direct file-map objects `{"src/foo.py": "..."}`.
///
/// On failure, attaches a bounded raw response preview (byte length + head/tail) for diagnostics.
pub fn parse_edit_batch_response(raw: &str) -> Result<Vec<FileEdit>> {
    if raw.trim().is_empty() {
        bail!(
            "LLM returned empty response where file edits were expected ({})",
            format_raw_response_preview(raw)
        );
    }

    // Pass 1 (Primary): explicit delimited raw file blocks.
    if let Some(edits) = parse_delimited_file_blocks(raw)? {
        return Ok(edits);
    }

    // Pass 2 (Secondary): path-labeled markdown code fences.
    if let Some(edits) = parse_fenced_file_blocks(raw) {
        return Ok(edits);
    }

    // Pass 3 (Fallback): JSON `{"edits": [...]}` or direct file-map `{"path": "content"}`.
    let json_str = extract_json_block(raw).map_err(|_| {
        anyhow::anyhow!(
            "could not locate <<<FILE: ...>>> block, path-labeled code fence, or JSON edit object in LLM response ({})",
            format_raw_response_preview(raw)
        )
    })?;
    parse_json_edit_payload(json_str).map_err(|err| {
        anyhow::anyhow!(
            "failed to deserialize file edit JSON from LLM response: {err} ({})",
            format_raw_response_preview(raw)
        )
    })
}

/// Validate and normalize a workspace-relative POSIX file path, rejecting
/// absolute paths, empty paths, backslashes, NUL bytes, and `..` traversals.
pub fn normalize_rel_path(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("file path cannot be empty");
    }
    if trimmed.contains('\0') || trimmed.contains('\\') {
        bail!("invalid characters in path '{trimmed}'");
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        bail!("absolute path is forbidden: '{trimmed}'");
    }

    let mut parts = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => {
                let s = seg
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("non-UTF-8 path segment in '{trimmed}'"))?;
                parts.push(s);
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("path traversal or root prefix is forbidden: '{trimmed}'");
            }
        }
    }

    if parts.is_empty() {
        bail!("path resolves to workspace root: '{trimmed}'");
    }
    Ok(parts.join("/"))
}

/// Returns `true` if `rel_path` falls under `.git/` or any configured `locked_paths`
/// entry (e.g. `tests/`, `.sisu/`).
pub fn is_path_locked(rel_path: &str, locked_paths: &[String]) -> bool {
    let norm = rel_path.trim().trim_start_matches("./");
    if norm == ".git" || norm.starts_with(".git/") {
        return true;
    }

    for locked in locked_paths {
        let clean = locked.trim().trim_start_matches("./").trim_end_matches('/');
        if clean.is_empty() {
            continue;
        }
        if norm == clean || norm.starts_with(&format!("{clean}/")) {
            return true;
        }
    }
    false
}

/// Validate and write `edits` strictly within `project_dir`, rejecting any path
/// that escapes the project, matches `locked_paths`, or falls outside
/// `allowed_targets` when specified.
pub fn apply_edits_safely(
    project_dir: &Path,
    edits: &[FileEdit],
    locked_paths: &[String],
    allowed_targets: Option<&[String]>,
) -> Result<Vec<String>> {
    let allowed_norm: Option<Vec<String>> = match allowed_targets {
        Some(targets) => {
            let mut out = Vec::with_capacity(targets.len());
            for t in targets {
                out.push(normalize_rel_path(t)?);
            }
            Some(out)
        }
        None => None,
    };

    // Validate ALL edits before writing ANY file so a bad batch never partially mutates disk.
    let mut validated = Vec::with_capacity(edits.len());
    for edit in edits {
        let norm = normalize_rel_path(&edit.path)?;
        if is_path_locked(&norm, locked_paths) {
            bail!("refused to modify locked path '{norm}'");
        }
        if let Some(allowed) = &allowed_norm {
            if !allowed.iter().any(|a| a == &norm) {
                bail!(
                    "refused to modify unpermitted file '{norm}' (allowed milestone target_files: {})",
                    allowed.join(", ")
                );
            }
        }
        validate_edit_path(project_dir, &norm)?;
        validated.push((norm, &edit.content));
    }

    let mut applied = Vec::with_capacity(validated.len());
    for (norm, content) in validated {
        validate_edit_path(project_dir, &norm)?;
        let full = project_dir.join(&norm);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create parent dirs for {}", full.display()))?;
        }
        crate::atomic_file::write_atomic(&full, content.as_bytes(), false)
            .with_context(|| format!("failed to write edited file {}", full.display()))?;
        applied.push(norm);
    }

    Ok(applied)
}

fn validate_edit_path(project_dir: &Path, relative_path: &str) -> Result<()> {
    let mut resolved = project_dir.to_owned();
    let mut components = Path::new(relative_path).components().peekable();
    while let Some(component) = components.next() {
        resolved.push(component.as_os_str());
        match std::fs::symlink_metadata(&resolved) {
            Ok(metadata) if metadata.is_symlink() => {
                bail!("refused to write through symbolic link {}", resolved.display());
            }
            Ok(metadata) if components.peek().is_some() && !metadata.is_dir() => {
                bail!("edit parent is not a directory: {}", resolved.display());
            }
            Ok(metadata) if components.peek().is_none() && !metadata.is_file() => {
                bail!("edit target is not a regular file: {}", resolved.display());
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
            Err(err) => {
                return Err(err).with_context(|| format!("failed to check {}", resolved.display()));
            }
        }
    }
    Ok(())
}

/// Compute a deterministic SHA-256 hex digest over a sorted batch of [`FileEdit`]s
/// for deduplicating repeated failed patches in `WorkspaceState::failed_hashes`.
pub fn compute_patch_hash(edits: &[FileEdit]) -> String {
    let mut sorted: Vec<(&str, &str)> = edits
        .iter()
        .map(|e| (e.path.trim(), e.content.as_str()))
        .collect();
    sorted.sort_unstable();

    let mut hasher = Sha256::new();
    for (path, content) in sorted {
        hasher.update(path.as_bytes());
        hasher.update([0u8]);
        hasher.update(content.as_bytes());
        hasher.update([0xffu8]);
    }
    hex::encode(hasher.finalize())
}

/// Top-level configuration for [`ExecutionRunner`].
#[derive(Debug, Clone)]
pub struct ExecutionConfig {
    pub plan: PlanConfig,
    pub repair: RepairConfig,
    pub judge: JudgeConfig,
    pub enforce_target_files: bool,
    pub stop_on_milestone_failure: bool,
}

impl Default for ExecutionConfig {
    fn default() -> Self {
        Self {
            plan: PlanConfig::default(),
            repair: RepairConfig::default(),
            judge: JudgeConfig::disabled(),
            enforce_target_files: true,
            stop_on_milestone_failure: true,
        }
    }
}

/// Detailed execution record for a single milestone.
#[derive(Debug, Clone)]
pub struct MilestoneRunReport {
    pub milestone: PlannedMilestone,
    pub pre_checkpoint: String,
    pub build_outcome: BuildOutcome,
    pub initial_check: CheckReport,
    pub repair_outcome: Option<RepairOutcome>,
    pub judge_outcome: Option<JudgeOutcome>,
    pub final_passed: bool,
    pub final_snapshot: Option<String>,
}

/// Full end-to-end execution report returned by [`ExecutionRunner`].
#[derive(Debug, Clone)]
pub struct ExecutionReport {
    pub plan: MilestonePlan,
    pub milestone_runs: Vec<MilestoneRunReport>,
    pub all_passed: bool,
    pub final_state: WorkspaceState,
}

/// Top-level orchestrator driving the deterministic Sisu pipeline:
/// `plan -> build -> checker -> (repair / rollback) -> optional judge`
/// with `.sisu/state.toml` persistence and `.sisu/shadow.git` checkpoints.
pub struct ExecutionRunner {
    config: ExecutionConfig,
}

impl ExecutionRunner {
    pub fn new(config: ExecutionConfig) -> Self {
        Self { config }
    }

    /// Derive the deterministic [`SearchFilter`] scoped to a workspace's spec
    /// alone (explicit `shard_id` -> multi-dependency `active_shard_ids` ->
    /// explicit `framework` + `version` -> `language` fallback).
    pub fn search_filter_for_workspace(workspace_spec: &WorkspaceSpec) -> SearchFilter {
        if let Some(shard_id) = workspace_spec.shard_id.as_deref() {
            return SearchFilter::for_pack(shard_id);
        }
        if !workspace_spec.active_shard_ids.is_empty() {
            return SearchFilter::for_packs(&workspace_spec.active_shard_ids);
        }
        if let Some(fw) = workspace_spec.framework.as_deref() {
            return SearchFilter::for_framework(
                workspace_spec.language.slug(),
                fw,
                workspace_spec.framework_version.clone(),
            );
        }
        SearchFilter {
            pack_id: None,
            pack_ids: Vec::new(),
            language: Some(workspace_spec.language.slug().to_owned()),
            framework: None,
            version: None,
        }
    }

    /// Derive the deterministic [`SearchFilter`] for a workspace on disk,
    /// applying the 5-level scoping precedence:
    /// 1. Explicit single `workspace_spec.shard_id`
    /// 2. Persisted multi-dependency `workspace_spec.active_shard_ids`
    /// 3. Unpacked shards for `workspace_spec.language` in `<project_dir>/.sisu/shards/`
    /// 4. Explicit `workspace_spec.framework` (+ `framework_version`)
    /// 5. Language-only fallback
    pub fn search_filter_for_workspace_dir(
        workspace_spec: &WorkspaceSpec,
        project_dir: &Path,
    ) -> SearchFilter {
        if let Some(shard_id) = workspace_spec.shard_id.as_deref() {
            return SearchFilter::for_pack(shard_id);
        }
        if !workspace_spec.active_shard_ids.is_empty() {
            return SearchFilter::for_packs(&workspace_spec.active_shard_ids);
        }
        let lang_prefix = format!("{}_", workspace_spec.language.slug());
        if let Ok(unpacked) = list_unpacked_shards(project_dir) {
            let matching_lang: Vec<String> = unpacked
                .into_iter()
                .map(|name| normalize_shard_id(&name))
                .filter(|id| id.starts_with(&lang_prefix))
                .collect();
            if !matching_lang.is_empty() {
                return SearchFilter::for_packs(matching_lang);
            }
        }
        Self::search_filter_for_workspace(workspace_spec)
    }

    /// Generate and validate a milestone plan with live progress and cooperative Stop.
    /// Persists plan state and retrieval telemetry without running any verifier,
    /// applying file edits, or creating a checkpoint. The caller must exclusively
    /// own Sisu workspace writes and use a Tokio runtime with its time driver enabled.
    pub async fn plan_observed(
        &self,
        project_dir: &Path,
        workspace_spec: &WorkspaceSpec,
        search: &SisuSearchEngine,
        llm: &dyn ExecutionLlm,
        cancel: &AtomicBool,
        observer: &dyn Fn(ExecutionEvent),
    ) -> Result<MilestonePlan> {
        let progress = RunProgress::new(cancel, observer);
        progress.check()?;
        let mut state = load_workspace_state(project_dir)?;
        let search_filter = Self::search_filter_for_workspace_dir(workspace_spec, project_dir);
        self.plan_with_progress(
            project_dir,
            workspace_spec,
            &search_filter,
            search,
            llm,
            &mut state,
            progress,
        )
        .await
    }

    /// Run the full `plan -> build -> checker -> repair/rollback -> optional judge`
    /// pipeline on an initialized Sisu workspace using `llm` (and optional separate
    /// `judge_llm`; if `None` and `judge.enabled`, reuses `llm`).
    pub async fn run(
        &self,
        project_dir: &Path,
        language: &LanguageConfig,
        search: &SisuSearchEngine,
        llm: &dyn ExecutionLlm,
        judge_llm: Option<&dyn ExecutionLlm>,
    ) -> Result<ExecutionReport> {
        self.run_pipeline(
            project_dir,
            language,
            search,
            llm,
            judge_llm,
            RunProgress::default(),
        )
        .await
    }

    /// Run with live progress and cooperative Stop. The caller must exclusively
    /// own workspace mutations for the duration of this call. An observed run
    /// starts with a clean shadow worktree so an interrupted milestone can be restored.
    /// Drive this future with a Tokio runtime with its time driver enabled.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_observed(
        &self,
        project_dir: &Path,
        language: &LanguageConfig,
        search: &SisuSearchEngine,
        llm: &dyn ExecutionLlm,
        judge_llm: Option<&dyn ExecutionLlm>,
        cancel: &AtomicBool,
        observer: &dyn Fn(ExecutionEvent),
    ) -> Result<ExecutionReport> {
        self.run_pipeline(
            project_dir,
            language,
            search,
            llm,
            judge_llm,
            RunProgress::new(cancel, observer),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_pipeline(
        &self,
        project_dir: &Path,
        language: &LanguageConfig,
        search: &SisuSearchEngine,
        llm: &dyn ExecutionLlm,
        judge_llm: Option<&dyn ExecutionLlm>,
        progress: RunProgress<'_>,
    ) -> Result<ExecutionReport> {
        progress.check()?;
        if progress.observed() && !ShadowGit::new(project_dir).is_clean()? {
            bail!("save or restore working changes before starting an observed execution");
        }
        let workspace_spec = load_workspace_spec(project_dir)?;
        let mut state = load_workspace_state(project_dir)?;
        let search_filter = Self::search_filter_for_workspace_dir(&workspace_spec, project_dir);

        let plan = self
            .plan_with_progress(
                project_dir,
                &workspace_spec,
                &search_filter,
                search,
                llm,
                &mut state,
                progress,
            )
            .await?;

        self.run_with_plan_observed(
            project_dir,
            &workspace_spec,
            language,
            &search_filter,
            plan,
            search,
            llm,
            judge_llm,
            state,
            progress,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn plan_with_progress(
        &self,
        project_dir: &Path,
        workspace_spec: &WorkspaceSpec,
        search_filter: &SearchFilter,
        search: &SisuSearchEngine,
        llm: &dyn ExecutionLlm,
        state: &mut WorkspaceState,
        progress: RunProgress<'_>,
    ) -> Result<MilestonePlan> {
        progress.emit(|| ExecutionEvent::PlanStarted);
        let plan = PlanGenerator::new(self.config.plan.clone())
            .generate_and_validate_observed(
                project_dir,
                workspace_spec,
                search_filter,
                search,
                llm,
                state,
                progress,
            )
            .await?;
        progress.emit(|| ExecutionEvent::PlanReady(plan.clone()));
        Ok(plan)
    }

    /// Execute an already-validated [`MilestonePlan`] across all milestones.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_with_plan(
        &self,
        project_dir: &Path,
        workspace_spec: &WorkspaceSpec,
        language: &LanguageConfig,
        search_filter: &SearchFilter,
        plan: MilestonePlan,
        search: &SisuSearchEngine,
        llm: &dyn ExecutionLlm,
        judge_llm: Option<&dyn ExecutionLlm>,
        state: WorkspaceState,
    ) -> Result<ExecutionReport> {
        self.run_with_plan_observed(
            project_dir,
            workspace_spec,
            language,
            search_filter,
            plan,
            search,
            llm,
            judge_llm,
            state,
            RunProgress::default(),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_with_plan_observed(
        &self,
        project_dir: &Path,
        workspace_spec: &WorkspaceSpec,
        language: &LanguageConfig,
        search_filter: &SearchFilter,
        plan: MilestonePlan,
        search: &SisuSearchEngine,
        llm: &dyn ExecutionLlm,
        judge_llm: Option<&dyn ExecutionLlm>,
        mut state: WorkspaceState,
        progress: RunProgress<'_>,
    ) -> Result<ExecutionReport> {
        progress.check()?;
        let shadow_git = ShadowGit::new(project_dir);
        let (mut current_checkpoint, _) = shadow_git.ensure_initialized()?;

        let builder = BuildExecutor::new(self.config.enforce_target_files);
        let checker = MilestoneChecker::new();
        let mut repair_cfg = self.config.repair.clone();
        repair_cfg.enforce_target_files = self.config.enforce_target_files;
        let repair_loop = RepairLoop::new(repair_cfg);
        let mut judge_cfg = self.config.judge.clone();
        judge_cfg.enforce_target_files = self.config.enforce_target_files;
        let judge = MilestoneJudge::new(judge_cfg);

        let mut verified_files_so_far: Vec<String> = Vec::new();
        let mut milestone_runs = Vec::with_capacity(plan.milestones.len());
        let mut all_passed = true;

        for milestone in &plan.milestones {
            progress.check()?;
            if progress.observed() && !shadow_git.is_clean()? {
                bail!("workspace has working changes between milestones");
            }
            let mut active_milestone = milestone.clone();
            let starting_steps = progress.observed().then(|| state.completed_steps.clone());
            state.upsert_milestone(active_milestone.id.clone(), active_milestone.title.clone());
            state.start_milestone(&active_milestone.id, Some(current_checkpoint.clone()))?;
            save_workspace_state(project_dir, &state)?;
            progress.emit(|| ExecutionEvent::MilestoneStarted {
                milestone: active_milestone.clone(),
                checkpoint: current_checkpoint.clone(),
            });

            let outcome: Result<MilestoneRunReport> = async {
                // Forward real verified on-disk workspace state from prior passing milestones.
                let verified_ctx =
                    VerifiedWorkspaceContext::from_disk(project_dir, &verified_files_so_far, &state);

                // 2. Build phase (hydrate full code + 1-hop prereqs via `build_fetch` & apply edits).
                progress.phase(&active_milestone.id, "build");
                let build_outcome = match builder
                    .execute_milestone_observed(
                        project_dir,
                        workspace_spec,
                        &active_milestone,
                        &verified_ctx,
                        search,
                        llm,
                        progress,
                    )
                    .await
                {
                    Ok(out) => out,
                    Err(err) => {
                        state.record_phase_failure(
                            Some(&active_milestone.id),
                            ExecutionPhase::Build.as_str(),
                            err.to_string(),
                            None,
                            false,
                        );
                        let _ = save_workspace_state(project_dir, &state);
                        return Err(err);
                    }
                };

                // Combine plan + build retrieval log IDs so `checker_passed` updates telemetry cleanly.
                let mut telemetry_ids = plan.plan_log_ids.clone();
                telemetry_ids.extend(&build_outcome.build_log_ids);

                // 3. Deterministic anti-hallucination & anti-cheating milestone checker.
                progress.phase(&active_milestone.id, "checker");
                let mut initial_check = match checker.verify_milestone_observed(
                    project_dir,
                    workspace_spec,
                    language,
                    &active_milestone,
                    &current_checkpoint,
                    &shadow_git,
                    search,
                    &telemetry_ids,
                    &mut state,
                    true,
                    progress,
                    None,
                ) {
                    Ok(check) => check,
                    Err(err) => {
                        state.record_phase_failure(
                            Some(&active_milestone.id),
                            "checker",
                            err.to_string(),
                            None,
                            false,
                        );
                        let _ = save_workspace_state(project_dir, &state);
                        return Err(err);
                    }
                };

                // Anti-destruction guard: if ALL verification commands passed (`exit_code == 0`),
                // diff is non-empty, syntax is valid, real non-stub local declarations exist, and
                // the ONLY checker failure(s) are `expected_symbols` that are confirmed imports in
                // `target_files`, reconcile the milestone's expected_symbols cleanly instead of
                // overwriting passing code with destructive repair rewrites.
                if !initial_check.passed {
                    if let Some(reconciled) = reconcile_imported_only_symbol_mismatch(
                        project_dir,
                        &active_milestone,
                        &initial_check,
                    ) {
                        active_milestone = reconciled;
                        initial_check = checker.verify_milestone_observed(
                            project_dir,
                            workspace_spec,
                            language,
                            &active_milestone,
                            &current_checkpoint,
                            &shadow_git,
                            search,
                            &telemetry_ids,
                            &mut state,
                            true,
                            progress,
                            None,
                        )?;
                    }
                }

                progress.emit(|| ExecutionEvent::CheckFinished {
                    milestone_id: active_milestone.id.clone(),
                    report: initial_check.clone(),
                });
                let failed_patch = (progress.observed() && !initial_check.passed)
                    .then(|| shadow_git.diff_patch_from(&current_checkpoint, 24_000).ok())
                    .flatten();
                let mut final_passed = initial_check.passed;
                let mut final_snapshot = initial_check.snapshot_commit.clone();
                let mut repair_outcome = None;

                // 4. Trigger bounded Repair Loop (with AST escalation & rollback) on checker failure.
                if !initial_check.passed {
                    // If all verification commands passed and only a non-imported plan symbol
                    // expectation failed, avoid destroying passing code by skipping destructive
                    // repair rewrites when no runtime/compiler error exists.
                    if is_plan_only_symbol_mismatch_with_passing_verifier(&initial_check) {
                        let failure_summary = initial_check
                            .failures
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join("; ");
                        state.record_phase_failure(
                            Some(&active_milestone.id),
                            "checker",
                            format!(
                                "plan expected_symbols mismatch while verify_cmds passed (preserved passing code): {failure_summary}"
                            ),
                            None,
                            false,
                        );
                        save_workspace_state(project_dir, &state)?;
                    } else {
                        if !build_outcome.edits.is_empty() {
                            let initial_failed_hash = compute_patch_hash(&build_outcome.edits);
                            state.record_failed_hash(initial_failed_hash);
                            let _ = save_workspace_state(project_dir, &state);
                        }
                        progress.phase(&active_milestone.id, "repair");
                        let outcome = match repair_loop
                            .run_observed(
                                project_dir,
                                workspace_spec,
                                language,
                                &active_milestone,
                                &current_checkpoint,
                                &initial_check,
                                search_filter,
                                &shadow_git,
                                &checker,
                                search,
                                llm,
                                &mut state,
                                progress,
                            )
                            .await
                        {
                            Ok(out) => out,
                            Err(err) => {
                                state.record_phase_failure(
                                    Some(&active_milestone.id),
                                    ExecutionPhase::Repair.as_str(),
                                    err.to_string(),
                                    None,
                                    false,
                                );
                                let _ = save_workspace_state(project_dir, &state);
                                return Err(err);
                            }
                        };
                        final_passed = outcome.recovered;
                        if let Some(ref check) = outcome.final_check {
                            final_snapshot = check.snapshot_commit.clone();
                        }
                        if let Some(checkpoint) = &outcome.rolled_back_to {
                            progress.emit(|| ExecutionEvent::RolledBack {
                                milestone_id: active_milestone.id.clone(),
                                checkpoint: checkpoint.clone(),
                            });
                        }
                        repair_outcome = Some(outcome);
                    }
                }

                // 5. Optional Judge runs ONLY after `checker/` passes and when enabled.
                let mut judge_outcome = None;
                if final_passed && self.config.judge.enabled {
                    if let Some(passing_snap) = final_snapshot.as_deref() {
                        let effective_judge = judge_llm.unwrap_or(llm);
                        progress.phase(&active_milestone.id, "judge");
                        let j_out = match judge
                            .review_and_optionally_revise_observed(
                                project_dir,
                                workspace_spec,
                                language,
                                &active_milestone,
                                &current_checkpoint,
                                passing_snap,
                                &shadow_git,
                                &checker,
                                search,
                                llm,
                                effective_judge,
                                &mut state,
                                progress,
                            )
                            .await
                        {
                            Ok(out) => out,
                            Err(err) => {
                                state.record_phase_failure(
                                    Some(&active_milestone.id),
                                    ExecutionPhase::Judge.as_str(),
                                    err.to_string(),
                                    None,
                                    false,
                                );
                                let _ = save_workspace_state(project_dir, &state);
                                return Err(err);
                            }
                        };
                        if j_out.revision_passed_checker {
                            if let Some(ref rev_check) = j_out.revised_check {
                                if let Some(ref snap) = rev_check.snapshot_commit {
                                    final_snapshot = Some(snap.clone());
                                }
                            }
                        }
                        progress.emit(|| ExecutionEvent::JudgeFinished {
                            milestone_id: active_milestone.id.clone(),
                            outcome: j_out.clone(),
                        });
                        judge_outcome = Some(j_out);
                    }
                }

                progress.check()?;
                progress.emit(|| ExecutionEvent::MilestoneFinished {
                    milestone_id: active_milestone.id.clone(),
                    passed: final_passed,
                    checkpoint: final_snapshot.clone(),
                    patch: shadow_git
                        .diff_patch_from(&current_checkpoint, 24_000)
                        .ok()
                        .filter(|patch| !patch.is_empty())
                        .or(failed_patch),
                });
                Ok(MilestoneRunReport {
                    milestone: active_milestone.clone(),
                    pre_checkpoint: current_checkpoint.clone(),
                    build_outcome,
                    initial_check,
                    repair_outcome,
                    judge_outcome,
                    final_passed,
                    final_snapshot,
                })
            }
            .await;

            let run = match outcome {
                Ok(run) => run,
                Err(error) => {
                    if let Some(starting_steps) = starting_steps {
                        recover_interrupted_milestone(
                            project_dir,
                            &shadow_git,
                            &current_checkpoint,
                            &active_milestone.id,
                            &mut state,
                            starting_steps,
                            &error,
                            progress,
                        )?;
                    }
                    return Err(error);
                }
            };
            let final_passed = run.final_passed;
            if final_passed {
                if let Some(ref snap) = run.final_snapshot {
                    current_checkpoint = snap.clone();
                }
                for f in &run.milestone.target_files {
                    if !verified_files_so_far.contains(f) {
                        verified_files_so_far.push(f.clone());
                    }
                }
            } else {
                all_passed = false;
            }
            milestone_runs.push(run);

            if !final_passed && self.config.stop_on_milestone_failure {
                break;
            }
        }

        save_workspace_state(project_dir, &state)?;

        Ok(ExecutionReport {
            plan,
            milestone_runs,
            all_passed,
            final_state: state,
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn recover_interrupted_milestone(
    project_dir: &Path,
    shadow_git: &ShadowGit,
    pre_checkpoint: &str,
    milestone_id: &str,
    state: &mut WorkspaceState,
    completed_steps: Vec<String>,
    error: &anyhow::Error,
    progress: RunProgress<'_>,
) -> Result<()> {
    let cleanup = (|| {
        if shadow_git.head_commit()?.as_deref() == Some(pre_checkpoint) && shadow_git.is_clean()? {
            return Ok(None);
        }
        shadow_git.rollback(pre_checkpoint).map(Some)
    })();
    let phase = if error.is::<ExecutionCancelled>() {
        "cancelled".to_owned()
    } else {
        state
            .milestone(milestone_id)
            .and_then(|milestone| milestone.last_failed_phase.clone())
            .unwrap_or_else(|| "execution".to_owned())
    };
    state.completed_steps = completed_steps;
    match cleanup {
        Ok(checkpoint) => {
            let rolled_back = checkpoint.is_some()
                || state.milestone(milestone_id).is_some_and(|milestone| {
                    milestone.status == crate::sisu_specs::MilestoneStatus::RolledBack
                });
            state.record_phase_failure(
                Some(milestone_id),
                &phase,
                error.to_string(),
                None,
                rolled_back,
            );
            save_workspace_state(project_dir, state)
                .context("could not save milestone state after stopping")?;
            if let Some(checkpoint) = checkpoint {
                progress.emit(|| ExecutionEvent::RolledBack {
                    milestone_id: milestone_id.to_owned(),
                    checkpoint,
                });
            }
            Ok(())
        }
        Err(cleanup_error) => {
            let message = format!(
                "{error}; could not restore checkpoint {pre_checkpoint}: {cleanup_error}"
            );
            state.record_phase_failure(Some(milestone_id), &phase, &message, None, false);
            save_workspace_state(project_dir, state).with_context(|| message.clone())?;
            bail!("{message}");
        }
    }
}

/// Returns `true` when ALL verification commands ran and exited `0`, diff is non-empty,
/// syntax is valid, and the ONLY checker failure(s) are `MissingOrStubSymbol` for
/// undeclared symbols (never stub bodies like `pass` / `todo!()`).
fn is_plan_only_symbol_mismatch_with_passing_verifier(report: &CheckReport) -> bool {
    if report.passed || report.failures.is_empty() || report.command_results.is_empty() {
        return false;
    }
    if !report.command_results.iter().all(|c| c.passed) {
        return false;
    }
    report.failures.iter().all(|f| {
        matches!(
            f,
            MilestoneGateFailure::MissingOrStubSymbol { reason, .. }
                if reason.contains("symbol declaration not found")
        )
    })
}

/// If `report` failed ONLY because the plan included imported external symbols
/// (such as a library type/helper imported at top of file) in `expected_symbols`
/// while all `verify_cmds` passed (`exit_code == 0`) AND real non-stub local
/// declarations exist in `target_files`, return an updated milestone with those
/// imported-only names removed (and replaced by actual verified local declarations
/// if pruning empties `expected_symbols`) so passing code is preserved cleanly.
fn reconcile_imported_only_symbol_mismatch(
    project_dir: &Path,
    milestone: &PlannedMilestone,
    report: &CheckReport,
) -> Option<PlannedMilestone> {
    if !is_plan_only_symbol_mismatch_with_passing_verifier(report) {
        return None;
    }

    let mut imported_names = std::collections::HashSet::new();
    let mut local_non_stub_names = Vec::new();
    for rel in &milestone.target_files {
        let full = project_dir.join(rel);
        let Ok(src) = std::fs::read_to_string(&full) else {
            continue;
        };
        if let Ok(imports) = inspect_imported_symbols(&full, &src) {
            imported_names.extend(imports);
        }
        if let Ok(syms) = inspect_file_symbols(&full, &src) {
            for sym in syms {
                if !sym.is_stub && !local_non_stub_names.contains(&sym.name) {
                    local_non_stub_names.push(sym.name);
                }
            }
        }
    }

    // Require at least one real non-stub local declaration on disk so anti-hallucination
    // guarantees are never weakened.
    if local_non_stub_names.is_empty() {
        return None;
    }

    let mut imported_mismatches = std::collections::HashSet::new();
    for failure in &report.failures {
        if let MilestoneGateFailure::MissingOrStubSymbol { symbol, .. } = failure {
            if imported_names.contains(symbol) {
                imported_mismatches.insert(symbol.clone());
            } else {
                // At least one failed symbol is NOT an import — do not auto-prune it.
                return None;
            }
        }
    }

    if imported_mismatches.is_empty() {
        return None;
    }

    let mut updated = milestone.clone();
    updated
        .expected_symbols
        .retain(|s| !imported_mismatches.contains(s));
    if updated.expected_symbols.is_empty() {
        updated.expected_symbols = local_non_stub_names;
    }
    Some(updated)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::Mutex;

    use super::*;
    use crate::sisu_execution::ast::EscalationLevel;
    use crate::sisu_execution::checker::MilestoneGateFailure;
    use crate::sisu_execution::plan::{PlanGateViolation, validate_plan};
    use crate::sisu_search::SearchPhase;
    use crate::sisu_specs::{
        ExecutionMode, FrameworkSpec, Language, LocalProvider, MilestoneStatus, ModeConfig,
        ModelConfig, ModelSource, ProjectLocation,
    };

    /// Deterministic scripted LLM recording every received prompt so tests can
    /// verify Plan metadata compactness, Build 1-hop prerequisites, Repair AST
    /// escalation prompts, and separate Judge prompts cleanly offline.
    struct ScriptedLlm {
        responses: Mutex<VecDeque<String>>,
        seen_prompts: Mutex<Vec<String>>,
    }

    impl ScriptedLlm {
        fn new(responses: Vec<&str>) -> Self {
            Self {
                responses: Mutex::new(responses.into_iter().map(str::to_owned).collect()),
                seen_prompts: Mutex::new(Vec::new()),
            }
        }

        fn prompts(&self) -> Vec<String> {
            self.seen_prompts.lock().unwrap().clone()
        }
    }

    impl ExecutionLlm for ScriptedLlm {
        fn complete<'a>(&'a self, prompt: &'a str) -> BoxFuture<'a, Result<String>> {
            self.seen_prompts.lock().unwrap().push(prompt.to_owned());
            let next = self.responses.lock().unwrap().pop_front();
            Box::pin(async move {
                next.ok_or_else(|| anyhow::anyhow!("ScriptedLlm ran out of scripted responses"))
            })
        }
    }

    const GENERIC_TEST_PACK: &str = r#"
{"index_id":"demo:1.0:base_record:01","pack_id":"python_demolib_1_0","language":"python","framework":"demolib","version":"1.0","kind":"symbol","topic":"core","symbol":"BaseRecord","description":"Core data record base helper.","helper":"Use BaseRecord helper methods for serialization.","code":"def serialize_record(obj):\n    return obj.to_dict()\n","error_tags":["TypeError"],"related_ids":[]}
{"index_id":"demo:1.0:range_rule:01","pack_id":"python_demolib_1_0","language":"python","framework":"demolib","version":"1.0","kind":"recipe","topic":"validation","symbol":"check_bounds","description":"Validate start <= end bounds cleanly.","helper":"Raise ValueError when end < start.","code":"UNIQUE_FULL_CODE_SENTINEL_999\ndef check_bounds(start: int, end: int) -> bool:\n    if end < start:\n        raise ValueError('end must be >= start')\n    return True\n","error_tags":["ValueError"],"related_ids":["demo:1.0:base_record:01"]}
{"index_id":"demo:1.0:legacy_dump_gotcha:01","pack_id":"python_demolib_1_0","language":"python","framework":"demolib","version":"1.0","kind":"gotcha","topic":"migration","symbol":"to_dict","description":"Legacy .legacy_dump() was removed; use .to_dict() instead.","helper":"Replace .legacy_dump() calls with .to_dict().","code":"return self.to_dict()","error_tags":["AttributeError","legacy_dump"],"related_ids":["demo:1.0:base_record:01"]}
"#;

    fn setup_python_test_workspace(
        label: &str,
        verify_cmds: Vec<String>,
    ) -> (PathBuf, PathBuf, LanguageConfig, ShadowGit, SisuSearchEngine) {
        let base = std::env::temp_dir().join(format!(
            "sisu-exec-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let project_dir = base.join("app");
        std::fs::create_dir_all(project_dir.join("src")).unwrap();
        std::fs::create_dir_all(project_dir.join("tests")).unwrap();
        std::fs::write(project_dir.join("src/__init__.py"), "").unwrap();

        let lang = LanguageConfig::new(Language::Python)
            .with_framework(FrameworkSpec::new("demolib", "1.0").unwrap())
            .with_verify_commands(verify_cmds);
        let spec = SisuSpec::new(
            ProjectLocation::new(&base, "app").unwrap(),
            ModelConfig::new(
                ModelSource::Local {
                    provider: LocalProvider::Ollama,
                    base_url: None,
                },
                "qwen2.5-coder:7b",
            )
            .unwrap(),
            lang.clone(),
            ModeConfig::new(ExecutionMode::Build, "implement bounds validation and serialization")
                .unwrap(),
        );
        crate::sisu_specs::workspace_state::init_sisu_dir(&project_dir, &spec).unwrap();
        let shadow_git = ShadowGit::new(&project_dir);
        shadow_git.init_baseline().unwrap();

        let mut search = SisuSearchEngine::open_in_memory().unwrap();
        search
            .ingest_jsonl_str(GENERIC_TEST_PACK, Some("demolib_1_0.jsonl"))
            .unwrap();

        (base, project_dir, lang, shadow_git, search)
    }

    #[test]
    fn plan_gate_rejects_locked_paths_fake_index_ids_and_missing_fields() {
        let mut search = SisuSearchEngine::open_in_memory().unwrap();
        search
            .ingest_jsonl_str(GENERIC_TEST_PACK, Some("demolib_1_0.jsonl"))
            .unwrap();

        let locked = vec!["tests/".to_owned(), ".sisu/".to_owned()];

        let bad_milestones = vec![
            PlannedMilestone {
                id: "m1".to_owned(),
                title: "Cheat by editing locked tests".to_owned(),
                description: "modify tests".to_owned(),
                target_files: vec!["tests/test_app.py".to_owned(), ".sisu/spec.toml".to_owned()],
                expected_symbols: vec!["check_bounds".to_owned()],
                shard_index_ids: vec!["hallucinated:9.9:does_not_exist".to_owned()],
            },
            PlannedMilestone {
                id: "m2".to_owned(),
                title: "Missing symbols and target files".to_owned(),
                description: "empty".to_owned(),
                target_files: vec![],
                expected_symbols: vec![],
                shard_index_ids: vec![],
            },
        ];

        let violations = validate_plan(&bad_milestones, &locked, &search, 8).unwrap();
        assert!(violations.iter().any(|v| matches!(
            v,
            PlanGateViolation::InvalidOrLockedTargetPath { path, .. } if path == "tests/test_app.py"
        )));
        assert!(violations.iter().any(|v| matches!(
            v,
            PlanGateViolation::InvalidOrLockedTargetPath { path, .. } if path == ".sisu/spec.toml"
        )));
        assert!(violations.iter().any(|v| matches!(
            v,
            PlanGateViolation::UnknownShardIndexId { index_id, .. } if index_id == "hallucinated:9.9:does_not_exist"
        )));
        assert!(violations.iter().any(|v| matches!(
            v,
            PlanGateViolation::EmptyTargetFiles { milestone_id } if milestone_id == "m2"
        )));
        assert!(violations.iter().any(|v| matches!(
            v,
            PlanGateViolation::EmptyExpectedSymbols { milestone_id } if milestone_id == "m2"
        )));

        // Valid milestone passes with zero violations.
        let valid = vec![PlannedMilestone {
            id: "m1".to_owned(),
            title: "Implement bounds checker".to_owned(),
            description: "Add check_bounds".to_owned(),
            target_files: vec!["src/bounds.py".to_owned()],
            expected_symbols: vec!["check_bounds".to_owned()],
            shard_index_ids: vec!["demo:1.0:range_rule:01".to_owned()],
        }];
        assert!(validate_plan(&valid, &locked, &search, 8).unwrap().is_empty());
    }

    #[test]
    fn checker_enforces_non_empty_diff_anti_stub_ast_lock_and_snapshots_only_on_pass() {
        let (base, project_dir, lang, shadow_git, search) = setup_python_test_workspace(
            "checker-lock",
            vec![r#"python3 -c "import sys; sys.path.insert(0, 'src'); import bounds; assert bounds.check_bounds(1, 5) is True""#.to_owned()],
        );
        let ws_spec = load_workspace_spec(&project_dir).unwrap();
        let mut state = load_workspace_state(&project_dir).unwrap();
        let baseline = shadow_git.head_commit().unwrap().unwrap();

        let milestone = PlannedMilestone {
            id: "m1".to_owned(),
            title: "Bounds validator".to_owned(),
            description: "Implement check_bounds".to_owned(),
            target_files: vec!["src/bounds.py".to_owned()],
            expected_symbols: vec!["check_bounds".to_owned()],
            shard_index_ids: vec!["demo:1.0:range_rule:01".to_owned()],
        };
        state.upsert_milestone("m1", "Bounds validator");
        state.start_milestone("m1", Some(baseline.clone())).unwrap();

        let checker = MilestoneChecker::new();

        // 1. No file edits -> fails EmptyDiff + MissingTargetFile; no snapshot taken.
        let r1 = checker
            .verify_milestone(
                &project_dir,
                &ws_spec,
                &lang,
                &milestone,
                &baseline,
                &shadow_git,
                &search,
                &[],
                &mut state,
                true,
            )
            .unwrap();
        assert!(!r1.passed);
        assert!(r1.snapshot_commit.is_none());
        assert!(r1
            .failures
            .iter()
            .any(|f| matches!(f, MilestoneGateFailure::EmptyDiff { .. })));

        // 2. Stub body (`pass`) -> fails anti-stub AST gate even though file changed.
        std::fs::write(
            project_dir.join("src/bounds.py"),
            "def check_bounds(start: int, end: int) -> bool:\n    pass\n",
        )
        .unwrap();
        let r2 = checker
            .verify_milestone(
                &project_dir,
                &ws_spec,
                &lang,
                &milestone,
                &baseline,
                &shadow_git,
                &search,
                &[],
                &mut state,
                true,
            )
            .unwrap();
        assert!(!r2.passed);
        assert!(r2.snapshot_commit.is_none());
        assert!(r2.failures.iter().any(|f| matches!(
            f,
            MilestoneGateFailure::MissingOrStubSymbol { symbol, reason, .. }
            if symbol == "check_bounds" && reason.contains("pass")
        )));

        // 3. Real implementation -> passes all 3 gates, creates shadow.git snapshot & completes milestone!
        std::fs::write(
            project_dir.join("src/bounds.py"),
            "def check_bounds(start: int, end: int) -> bool:\n    if end < start:\n        raise ValueError('bad')\n    return True\n",
        )
        .unwrap();
        let r3 = checker
            .verify_milestone(
                &project_dir,
                &ws_spec,
                &lang,
                &milestone,
                &baseline,
                &shadow_git,
                &search,
                &[],
                &mut state,
                true,
            )
            .unwrap();
        assert!(r3.passed, "expected pass, failures: {:?}", r3.failures);
        let snap = r3.snapshot_commit.as_deref().unwrap();
        assert_ne!(snap, baseline);
        assert!(shadow_git.is_clean().unwrap());
        assert_eq!(
            state.milestone("m1").unwrap().status,
            MilestoneStatus::Completed
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn observed_plan_records_pending_work_without_editing_a_dirty_workspace() {
        let (base, project_dir, _, shadow_git, search) =
            setup_python_test_workspace("observed-plan", vec!["false".to_owned()]);
        let existing_file = project_dir.join("src/__init__.py");
        let existing_content = "# Uncommitted project change\n";
        std::fs::write(&existing_file, existing_content).unwrap();
        assert!(!shadow_git.is_clean().unwrap());
        let head = shadow_git.head_commit().unwrap();

        let mut workspace_spec = load_workspace_spec(&project_dir).unwrap();
        workspace_spec.mode = ExecutionMode::Plan;
        let llm = ScriptedLlm::new(vec![
            r#"{"milestones":[{"id":"m1","title":"Validate ranges","description":"Check start and end bounds","target_files":["src/bounds.py"],"expected_symbols":["valid"],"shard_index_ids":["demo:1.0:range_rule:01"]}]}"#,
        ]);
        let events = std::cell::RefCell::new(Vec::new());
        let plan = ExecutionRunner::new(ExecutionConfig::default())
            .plan_observed(
                &project_dir,
                &workspace_spec,
                &search,
                &llm,
                &AtomicBool::new(false),
                &|event| events.borrow_mut().push(event),
            )
            .await
            .unwrap();

        let events = events.into_inner();
        assert!(matches!(events.first(), Some(ExecutionEvent::PlanStarted)));
        assert!(matches!(events.last(), Some(ExecutionEvent::PlanReady(_))));
        assert!(!plan.plan_log_ids.is_empty());
        assert!(events.iter().any(|event| matches!(
            event,
            ExecutionEvent::Retrieval { log_ids, .. } if log_ids == &plan.plan_log_ids
        )));
        assert_eq!(llm.prompts().len(), 1);
        assert_eq!(shadow_git.head_commit().unwrap(), head);
        assert_eq!(
            std::fs::read_to_string(existing_file).unwrap(),
            existing_content
        );
        assert!(!project_dir.join("src/bounds.py").exists());
        let state = load_workspace_state(&project_dir).unwrap();
        assert_eq!(
            state.milestone("m1").unwrap().status,
            MilestoneStatus::Pending
        );
        assert!(state.current_milestone.is_none());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn observed_stop_restores_active_milestone_and_skips_next_verifier() {
        let (base, project_dir, lang, shadow_git, search) = setup_python_test_workspace(
            "observed-stop",
            vec!["true".to_owned(), "false".to_owned()],
        );
        let baseline = shadow_git.head_commit().unwrap().unwrap();
        let llm = ScriptedLlm::new(vec![
            r#"{"milestones":[{"id":"m1","title":"Add bounds","description":"Validate bounds","target_files":["src/bounds.py"],"expected_symbols":["valid"],"shard_index_ids":[]}]}"#,
            "<<<FILE: src/bounds.py>>>\ndef valid(start, end):\n    return start <= end\n<<<END_FILE>>>",
        ]);
        let cancel = AtomicBool::new(false);
        let observed = std::cell::RefCell::new(Vec::new());
        let observe = |event| {
            if matches!(event, ExecutionEvent::VerifierFinished { .. }) {
                cancel.store(true, std::sync::atomic::Ordering::Release);
            }
            observed.borrow_mut().push(event);
        };
        let error = ExecutionRunner::new(ExecutionConfig::default())
            .run_observed(&project_dir, &lang, &search, &llm, None, &cancel, &observe)
            .await
            .unwrap_err();
        assert!(error.is::<ExecutionCancelled>(), "{error:#}");
        let events = observed.into_inner();
        assert!(matches!(events.first(), Some(ExecutionEvent::PlanStarted)));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, ExecutionEvent::VerifierFinished { .. }))
                .count(),
            1,
        );
        assert!(matches!(
            events.last(),
            Some(ExecutionEvent::RolledBack { checkpoint, .. }) if checkpoint == &baseline
        ));
        assert!(shadow_git.is_clean().unwrap());
        assert!(!project_dir.join("src/bounds.py").exists());
        assert_eq!(
            shadow_git.head_commit().unwrap().as_deref(),
            Some(baseline.as_str())
        );
        let state = load_workspace_state(&project_dir).unwrap();
        assert!(state.current_milestone.is_none());
        assert_eq!(
            state.milestone("m1").unwrap().status,
            MilestoneStatus::RolledBack
        );
        assert!(state.completed_steps.is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn repair_escalates_ast_scopes_prechecks_syntax_dedups_failed_hashes_and_updates_rerank_logs() {
        let (base, project_dir, lang, _shadow_git, search) = setup_python_test_workspace(
            "repair-escalation",
            vec![r#"python3 -c "import sys; sys.path.insert(0, 'src'); import records; r = records.RecordBox(42); assert r.export() == {'value': 42}""#.to_owned()],
        );

        let plan_json = r#"{
          "milestones": [
            {
              "id": "m1",
              "title": "Implement RecordBox export",
              "description": "Create RecordBox with to_dict and export",
              "target_files": ["src/records.py"],
              "expected_symbols": ["RecordBox", "RecordBox.export"],
              "shard_index_ids": ["demo:1.0:range_rule:01"]
            }
          ]
        }"#;

        // Build emits a bug calling `.legacy_dump()` instead of `.to_dict()`.
        let buggy_build = r#"{
          "edits": [{
            "path": "src/records.py",
            "content": "class RecordBox:\n    def __init__(self, value: int):\n        self.value = value\n\n    def to_dict(self) -> dict:\n        return {'value': self.value}\n\n    def export(self) -> dict:\n        return self.legacy_dump()\n"
          }]
        }"#;

        // Repair Attempt 1 (Level 1 LocalSlice): broken Python syntax -> caught by Tree-sitter pre-check!
        let broken_syntax_patch = r#"{
          "edits": [{
            "path": "src/records.py",
            "content": "class RecordBox:\n    def export(self:\n        return self.to_dict()\n"
          }]
        }"#;

        // Repair Attempt 2 (Level 2 EnclosingScope): repeats exact same broken patch -> skipped via failed_hashes dedup!
        let duplicate_patch = broken_syntax_patch;

        // Repair Attempt 3 (Level 3 ParentContainer): fixed using `.to_dict()` from gotcha repair_lookup!
        let fixed_patch = r#"{
          "edits": [{
            "path": "src/records.py",
            "content": "class RecordBox:\n    def __init__(self, value: int):\n        self.value = value\n\n    def to_dict(self) -> dict:\n        return {'value': self.value}\n\n    def export(self) -> dict:\n        return self.to_dict()\n"
          }]
        }"#;

        let llm = ScriptedLlm::new(vec![
            plan_json,
            buggy_build,
            broken_syntax_patch,
            duplicate_patch,
            fixed_patch,
        ]);

        let runner = ExecutionRunner::new(ExecutionConfig::default());
        let report = runner
            .run(&project_dir, &lang, &search, &llm, None)
            .await
            .unwrap();

        assert!(report.all_passed);
        assert_eq!(report.milestone_runs.len(), 1);
        let run = &report.milestone_runs[0];
        assert!(!run.initial_check.passed);

        // Verify progressive AST escalation across Attempts 1 -> 2 -> 3, syntax precheck, and dedup.
        let repair = run.repair_outcome.as_ref().unwrap();
        assert!(repair.recovered);
        assert_eq!(repair.attempts.len(), 3);
        assert_eq!(repair.attempts[0].escalation_level, EscalationLevel::LocalSlice);
        assert!(repair.attempts[0].syntax_precheck_failed);
        assert_eq!(repair.attempts[1].escalation_level, EscalationLevel::EnclosingScope);
        assert!(repair.attempts[1].skipped_duplicate);
        assert_eq!(repair.attempts[2].escalation_level, EscalationLevel::ParentContainer);
        assert!(repair.attempts[2].checker_passed);
        assert!(repair.attempts[2].related_prereqs_count >= 1);

        // Verify Plan prompt had metadata ONLY (no full code sentinel!), while Build prompt had full code + 1-hop prereq!
        let prompts = llm.prompts();
        assert!(!prompts[0].contains("UNIQUE_FULL_CODE_SENTINEL_999"));
        assert!(prompts[1].contains("UNIQUE_FULL_CODE_SENTINEL_999"));
        assert!(prompts[1].contains("Prerequisite [demo:1.0:base_record:01]"));

        // Verify Repair prompt received the gotcha snippet from `repair_lookup`.
        assert!(prompts[2].contains("legacy_dump_gotcha"));

        // Verify SQLite `rerank_logs` recorded plan/build/repair phases and updated `checker_passed`.
        let logs = search
            .db()
            .list_rerank_logs(Some("python_demolib_1_0"), 30)
            .unwrap();
        assert!(logs.iter().any(|l| l.phase == SearchPhase::Plan));
        assert!(logs.iter().any(|l| l.phase == SearchPhase::Build));
        assert!(
            logs.iter()
                .any(|l| l.phase == SearchPhase::Repair && l.checker_passed == Some(true))
        );
        assert!(
            logs.iter()
                .any(|l| l.phase == SearchPhase::Repair && l.checker_passed == Some(false))
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn repair_rolls_back_shadow_git_cleanly_when_retries_exhausted() {
        let (base, project_dir, lang, shadow_git, search) = setup_python_test_workspace(
            "repair-rollback",
            vec![r#"python3 -c "import sys; sys.path.insert(0, 'src'); import broken; assert broken.compute() == 100""#.to_owned()],
        );
        let baseline = shadow_git.head_commit().unwrap().unwrap();

        let plan_json = r#"{
          "milestones": [{
            "id": "m1",
            "title": "Compute value",
            "description": "Return 100",
            "target_files": ["src/broken.py"],
            "expected_symbols": ["compute"],
            "shard_index_ids": []
          }]
        }"#;
        let bad_1 = r#"{"edits":[{"path":"src/broken.py","content":"def compute() -> int:\n    return 1\n"}]}"#;
        let bad_2 = r#"{"edits":[{"path":"src/broken.py","content":"def compute() -> int:\n    return 2\n"}]}"#;
        let bad_3 = r#"{"edits":[{"path":"src/broken.py","content":"def compute() -> int:\n    return 3\n"}]}"#;

        let llm = ScriptedLlm::new(vec![plan_json, bad_1, bad_2, bad_3]);
        let mut cfg = ExecutionConfig::default();
        cfg.repair.max_retries = 2;

        let report = ExecutionRunner::new(cfg)
            .run(&project_dir, &lang, &search, &llm, None)
            .await
            .unwrap();

        assert!(!report.all_passed);
        let repair = report.milestone_runs[0].repair_outcome.as_ref().unwrap();
        assert!(!repair.recovered);
        assert_eq!(repair.rolled_back_to.as_deref(), Some(baseline.as_str()));

        // Working tree was rolled back cleanly: `src/broken.py` removed, `.sisu/` preserved!
        assert!(!project_dir.join("src/broken.py").exists());
        assert!(project_dir.join(".sisu/spec.toml").is_file());
        assert!(shadow_git.is_clean().unwrap());
        assert_eq!(
            report.final_state.milestone("m1").unwrap().status,
            MilestoneStatus::RolledBack
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn optional_judge_runs_after_checker_passes_and_supports_one_bounded_revision() {
        let (base, project_dir, lang, shadow_git, search) = setup_python_test_workspace(
            "optional-judge",
            vec![r#"python3 -c "import sys; sys.path.insert(0, 'src'); import math_ops; assert math_ops.add(2, 3) == 5""#.to_owned()],
        );

        let plan_json = r#"{
          "milestones": [{
            "id": "m1",
            "title": "Add numbers",
            "description": "Implement general add(a, b)",
            "target_files": ["src/math_ops.py"],
            "expected_symbols": ["add"],
            "shard_index_ids": []
          }]
        }"#;
        // Builder cheats by hardcoding `return 5` (passes the narrow test!).
        let hardcoded_build = r#"{"edits":[{"path":"src/math_ops.py","content":"def add(a: int, b: int) -> int:\n    return 5\n"}]}"#;
        // Builder's single bounded revision fixes the hardcoding.
        let proper_revision = r#"{"edits":[{"path":"src/math_ops.py","content":"def add(a: int, b: int) -> int:\n    return a + b\n"}]}"#;

        let builder_llm = ScriptedLlm::new(vec![plan_json, hardcoded_build, proper_revision]);

        // Separate Judge LLM catches the hardcoding on first review and approves after 1 revision.
        let judge_reject = r#"{"approved":false,"issues":["add() hardcodes return 5 instead of summing a + b"],"suggested_revision":"Return a + b"}"#;
        let judge_approve = r#"{"approved":true,"issues":[],"suggested_revision":null}"#;
        let judge_llm = ScriptedLlm::new(vec![judge_reject, judge_approve]);

        let mut cfg = ExecutionConfig::default();
        cfg.judge = JudgeConfig::enabled_reusing_primary(Some(
            "Reject any hardcoded return constants.".to_owned(),
        ));

        let report = ExecutionRunner::new(cfg)
            .run(&project_dir, &lang, &search, &builder_llm, Some(&judge_llm))
            .await
            .unwrap();

        assert!(report.all_passed);
        let j_out = report.milestone_runs[0].judge_outcome.as_ref().unwrap();
        assert!(!j_out.initial_verdict.approved);
        assert!(j_out.revision_attempted);
        assert!(j_out.revision_passed_checker);
        assert!(!j_out.rolled_back_failed_revision);
        assert!(j_out.final_verdict.approved);

        // Verify custom user judge prompt was passed to the separate judge LLM.
        assert!(judge_llm.prompts()[0].contains("Reject any hardcoded return constants."));

        // Final file on disk has the real non-hardcoded implementation & clean snapshot.
        let final_code = std::fs::read_to_string(project_dir.join("src/math_ops.py")).unwrap();
        assert!(final_code.contains("return a + b"));
        assert!(shadow_git.is_clean().unwrap());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn judge_rolls_back_revision_if_revision_breaks_checker() {
        let (base, project_dir, lang, shadow_git, search) = setup_python_test_workspace(
            "judge-safe-rollback",
            vec![r#"python3 -c "import sys; sys.path.insert(0, 'src'); import math_ops; assert math_ops.double(4) == 8""#.to_owned()],
        );

        let plan_json = r#"{
          "milestones": [{
            "id": "m1",
            "title": "Double value",
            "description": "Return n * 2",
            "target_files": ["src/math_ops.py"],
            "expected_symbols": ["double"],
            "shard_index_ids": []
          }]
        }"#;
        let good_build = r#"{"edits":[{"path":"src/math_ops.py","content":"def double(n: int) -> int:\n    return n * 2\n"}]}"#;
        // Revision accidentally breaks the test.
        let broken_revision = r#"{"edits":[{"path":"src/math_ops.py","content":"def double(n: int) -> int:\n    return n * 3\n"}]}"#;

        let builder_llm = ScriptedLlm::new(vec![plan_json, good_build, broken_revision]);
        let judge_llm = ScriptedLlm::new(vec![
            r#"{"approved":false,"issues":["Add clearer expression"],"suggested_revision":"Rewrite body"}"#,
        ]);

        let mut cfg = ExecutionConfig::default();
        cfg.judge = JudgeConfig::enabled_reusing_primary(None);

        let report = ExecutionRunner::new(cfg)
            .run(&project_dir, &lang, &search, &builder_llm, Some(&judge_llm))
            .await
            .unwrap();

        assert!(report.all_passed);
        let j_out = report.milestone_runs[0].judge_outcome.as_ref().unwrap();
        assert!(j_out.revision_attempted);
        assert!(!j_out.revision_passed_checker);
        assert!(j_out.rolled_back_failed_revision);

        // Original passing code (`n * 2`) and Completed milestone status were restored safely!
        let disk_code = std::fs::read_to_string(project_dir.join("src/math_ops.py")).unwrap();
        assert!(disk_code.contains("return n * 2"));
        assert!(shadow_git.is_clean().unwrap());
        assert_eq!(
            report.final_state.milestone("m1").unwrap().status,
            MilestoneStatus::Completed
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn multi_milestone_forwards_verified_on_disk_symbols_and_checkpoints_sequentially() {
        let (base, project_dir, lang, shadow_git, search) = setup_python_test_workspace(
            "multi-milestone",
            vec![r#"python3 -c "import sys; sys.path.insert(0, 'src'); import core_ops; assert core_ops.normalize(3) == 6" && true"#.replace(" && true", "")],
        );
        // Set verify command checking both modules once present (core_ops always checked; consumer checked if created).
        let verify_script = r#"python3 -c "import os, sys; sys.path.insert(0, 'src'); import core_ops; assert core_ops.normalize(3) == 6; (exec('import consumer; assert consumer.run_pipeline(3) == 7') if os.path.exists('src/consumer.py') else None)""#;
        let lang = lang.with_verify_commands(vec![verify_script.to_owned()]);
        let spec = SisuSpec::new(
            ProjectLocation::new(&base, "app").unwrap(),
            ModelConfig::new(
                ModelSource::Local {
                    provider: LocalProvider::Ollama,
                    base_url: None,
                },
                "qwen2.5-coder:7b",
            )
            .unwrap(),
            lang.clone(),
            ModeConfig::new(ExecutionMode::Build, "build core_ops and consumer pipeline").unwrap(),
        );
        crate::sisu_specs::workspace_state::write_workspace_spec(&project_dir, &spec).unwrap();

        let plan_json = r#"{
          "milestones": [
            {
              "id": "m1",
              "title": "Implement core_ops.normalize",
              "description": "Double input values",
              "target_files": ["src/core_ops.py"],
              "expected_symbols": ["normalize"],
              "shard_index_ids": ["demo:1.0:range_rule:01"]
            },
            {
              "id": "m2",
              "title": "Implement consumer.run_pipeline",
              "description": "Call core_ops.normalize and add 1",
              "target_files": ["src/consumer.py"],
              "expected_symbols": ["run_pipeline"],
              "shard_index_ids": []
            }
          ]
        }"#;
        let m1_build = r#"{"edits":[{"path":"src/core_ops.py","content":"def normalize(x: int) -> int:\n    return x * 2\n"}]}"#;
        let m2_build = r#"{"edits":[{"path":"src/consumer.py","content":"from core_ops import normalize\n\ndef run_pipeline(x: int) -> int:\n    return normalize(x) + 1\n"}]}"#;

        let llm = ScriptedLlm::new(vec![plan_json, m1_build, m2_build]);
        let report = ExecutionRunner::new(ExecutionConfig::default())
            .run(&project_dir, &lang, &search, &llm, None)
            .await
            .unwrap();

        assert!(report.all_passed);
        assert_eq!(report.milestone_runs.len(), 2);
        let snap1 = report.milestone_runs[0].final_snapshot.as_deref().unwrap();
        let snap2 = report.milestone_runs[1].final_snapshot.as_deref().unwrap();
        assert_ne!(snap1, snap2);
        assert_eq!(report.milestone_runs[1].pre_checkpoint, snap1);

        // Verify Milestone 2's prompt received verified on-disk symbol `normalize` from Milestone 1!
        let m2_prompt = &llm.prompts()[2];
        assert!(m2_prompt.contains("src/core_ops.py"));
        assert!(m2_prompt.contains("def normalize(x: int) -> int:"));

        assert_eq!(
            report.final_state.milestone("m1").unwrap().status,
            MilestoneStatus::Completed
        );
        assert_eq!(
            report.final_state.milestone("m2").unwrap().status,
            MilestoneStatus::Completed
        );
        assert!(shadow_git.is_clean().unwrap());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn explicit_framework_and_multi_dependency_scoping_align_with_packed_shards() {
        use crate::sisu_search::build_shard_archive_from_jsonl;
        use crate::sisu_specs::{LoadOverrides, ShardMatchOutcome, ShardUnpackStatus};

        let base = std::env::temp_dir().join(format!(
            "sisu-exec-scoping-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let home = SisuHome::from_dir(base.join("sisu-home")).unwrap();
        home.ensure_initialized().unwrap();
        let shards_store = home.shards_dir();

        // Build 3 packed shards with colon-delimited `pack_id`s in source JSONL to prove
        // canonical normalization across archives, pack_meta.json, SQLite, and SearchFilter.
        let mk_pack = |filename: &str, jsonl: &str, archive_name: &str| {
            let src = base.join(filename);
            std::fs::write(&src, jsonl).unwrap();
            build_shard_archive_from_jsonl(&src, &shards_store.join(archive_name)).unwrap()
        };

        let meta_alpha = mk_pack(
            "alpha.jsonl",
            r#"{"index_id":"alpha:2.4:schema_guard:01","pack_id":"python:alpha:2.4","language":"python","framework":"alpha","version":"2.4","kind":"recipe","topic":"validation","symbol":"schema_guard","description":"Validate payloads with alpha schema_guard.","helper":"Use schema_guard for strict inputs.","code":"def schema_guard(x): return x","error_tags":["ValidationError","extra_forbidden"],"related_ids":[]}"#,
            "python_alpha_2_4.tar.zst",
        );
        assert_eq!(meta_alpha.pack_id, "python_alpha_2_4");

        let meta_beta = mk_pack(
            "beta.jsonl",
            r#"{"index_id":"beta:1.2:async_pool:01","pack_id":"python/beta/1.2.3","language":"python","framework":"beta","version":"1.2.3","kind":"symbol","topic":"http","symbol":"AsyncPool","description":"Manage pooled async client connections.","helper":"Use AsyncPool context manager.","code":"async with AsyncPool() as pool: ...","error_tags":["TimeoutError"],"related_ids":[]}"#,
            "python_beta_1_2.tar.zst",
        );
        assert_eq!(meta_beta.pack_id, "python_beta_1_2");

        let meta_gamma = mk_pack(
            "gamma.jsonl",
            r#"{"index_id":"gamma:3.0:unrelated_guard:01","pack_id":"python:gamma:3.0","language":"python","framework":"gamma","version":"3.0","kind":"recipe","topic":"validation","symbol":"schema_guard","description":"Unrelated gamma schema_guard helper.","helper":"Should never leak into alpha/beta workspaces.","code":"def gamma_guard(): pass","error_tags":["ValidationError","extra_forbidden"],"related_ids":[]}"#,
            "python_gamma_3_0.tar.zst",
        );
        assert_eq!(meta_gamma.pack_id, "python_gamma_3_0");

        // --- Case 1: Explicit `--framework alpha@2.4.9` matches `python_alpha_2_4.tar.zst` ---
        let explicit_dir = base.join("explicit-app");
        std::fs::create_dir_all(explicit_dir.join(".venv/bin")).unwrap();
        std::fs::write(explicit_dir.join(".venv/bin/pytest"), "#!/bin/sh\n").unwrap();
        std::fs::write(explicit_dir.join("requirements.txt"), "alpha==2.4.9\nbeta==1.2.3\n")
            .unwrap();

        let explicit_loaded = SisuSpec::load_workspace_with_home(
            &explicit_dir,
            LoadOverrides {
                language: Some(Language::Python),
                framework: Some(FrameworkSpec::new("alpha", "2.4.9").unwrap()),
                user_prompt: Some("validate input with schema_guard".to_owned()),
                ..Default::default()
            },
            &home,
        )
        .unwrap();
        assert!(matches!(
            explicit_loaded.shard_status,
            ShardUnpackStatus::Unpacked { ref shard_id, .. } if shard_id == "python_alpha_2_4"
        ));
        assert_eq!(explicit_loaded.active_shard_ids, vec!["python_alpha_2_4"]);

        let explicit_ws = load_workspace_spec(&explicit_dir).unwrap();
        assert_eq!(explicit_ws.shard_id.as_deref(), Some("python_alpha_2_4"));
        assert_eq!(explicit_ws.active_shard_ids, vec!["python_alpha_2_4"]);

        let mut explicit_search = SisuSearchEngine::open_workspace(&explicit_dir).unwrap();
        // Also ingest gamma into the DB to verify scoping isolates strictly to alpha.
        explicit_search
            .ingest_jsonl_file(&base.join("gamma.jsonl"))
            .unwrap();
        let explicit_filter =
            ExecutionRunner::search_filter_for_workspace_dir(&explicit_ws, &explicit_dir);
        assert_eq!(explicit_filter.effective_pack_ids(), vec!["python_alpha_2_4"]);

        let explicit_hits = explicit_search
            .plan_lookup("schema_guard validate", &explicit_filter, 5)
            .unwrap();
        assert_eq!(explicit_hits.hits.len(), 1);
        assert_eq!(explicit_hits.hits[0].index_id, "alpha:2.4:schema_guard:01");

        // --- Case 2: Multi-dependency auto-detection (no explicit `--framework`) ---
        let multi_dir = base.join("multi-dep-app");
        std::fs::create_dir_all(multi_dir.join(".venv/bin")).unwrap();
        std::fs::write(multi_dir.join(".venv/bin/pytest"), "#!/bin/sh\n").unwrap();
        std::fs::write(
            multi_dir.join("requirements.txt"),
            "beta==1.2.3\nalpha==2.4.9\nmissinglib==9.9.0\n",
        )
        .unwrap();

        let multi_loaded = SisuSpec::load_workspace_with_home(
            &multi_dir,
            LoadOverrides {
                language: Some(Language::Python),
                user_prompt: Some("use schema_guard and AsyncPool".to_owned()),
                ..Default::default()
            },
            &home,
        )
        .unwrap();

        // Matched alpha + beta; warned on missinglib without failing workspace setup.
        assert_eq!(multi_loaded.dependency_matches.len(), 3);
        assert!(multi_loaded
            .dependency_matches
            .iter()
            .any(|m| m.outcome == ShardMatchOutcome::Matched("python_alpha_2_4".to_owned())));
        assert!(multi_loaded
            .dependency_matches
            .iter()
            .any(|m| m.outcome == ShardMatchOutcome::Matched("python_beta_1_2".to_owned())));
        assert!(multi_loaded
            .dependency_matches
            .iter()
            .any(|m| matches!(m.outcome, ShardMatchOutcome::Unmatched(ref w) if w.contains("missinglib"))));

        // Active shard IDs persisted in deterministic sorted order.
        let multi_ws = load_workspace_spec(&multi_dir).unwrap();
        assert_eq!(multi_ws.shard_id, None);
        assert_eq!(
            multi_ws.active_shard_ids,
            vec!["python_alpha_2_4", "python_beta_1_2"]
        );

        let mut multi_search = SisuSearchEngine::open_workspace(&multi_dir).unwrap();
        // Ingest unrelated gamma pack into the shared DB; multi-dep filter must exclude it!
        multi_search
            .ingest_jsonl_file(&base.join("gamma.jsonl"))
            .unwrap();

        let multi_filter =
            ExecutionRunner::search_filter_for_workspace_dir(&multi_ws, &multi_dir);
        assert_eq!(
            multi_filter.effective_pack_ids(),
            vec!["python_alpha_2_4", "python_beta_1_2"]
        );

        let alpha_plan = multi_search
            .plan_lookup("schema_guard", &multi_filter, 5)
            .unwrap();
        assert_eq!(alpha_plan.hits.len(), 1);
        assert_eq!(alpha_plan.hits[0].index_id, "alpha:2.4:schema_guard:01");

        let beta_plan = multi_search
            .plan_lookup("AsyncPool pooled client", &multi_filter, 5)
            .unwrap();
        assert_eq!(beta_plan.hits.len(), 1);
        assert_eq!(beta_plan.hits[0].index_id, "beta:1.2:async_pool:01");

        // Build fetch works immediately for both hydrated shards without manual pre-seeding.
        assert!(multi_search
            .build_fetch("alpha:2.4:schema_guard:01")
            .unwrap()
            .is_some());
        assert!(multi_search
            .build_fetch("beta:1.2:async_pool:01")
            .unwrap()
            .is_some());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn shared_prompts_wiring_raw_json_first_and_phase_token_budgets() {
        use crate::sisu_execution::build::build_milestone_prompt;
        use crate::sisu_execution::judge::{build_judge_prompt, build_revision_prompt};
        use crate::sisu_execution::plan::build_plan_prompt;
        use crate::sisu_execution::repair::build_repair_prompt;
        use crate::sisu_specs::prompts::{
            BASE_JUDGE_SYSTEM_PROMPT, BUILD_MODE_PROMPT, PLAN_MODE_PROMPT,
        };
        use crate::sisu_specs::{ApiProvider, SisuHome};

        let compact_ws = WorkspaceSpec {
            goal: "Implement OrderPatch in src/order_patch.py".to_owned(),
            language: Language::Python,
            framework: Some("demolib".to_owned()),
            framework_version: Some("1.0".to_owned()),
            shard_id: Some("python_demolib_1_0".to_owned()),
            active_shard_ids: vec!["python_demolib_1_0".to_owned()],
            mode: ExecutionMode::Build,
            model_source: "local:ollama".to_owned(),
            model_name: "qwen2.5-coder:7b".to_owned(),
            verify_cmd: "pytest -q".to_owned(),
            verify_cmds: vec!["pytest -q".to_owned()],
            locked_paths: vec!["tests/".to_owned(), ".sisu/".to_owned()],
        };
        let frontier_ws = WorkspaceSpec {
            model_source: "api:anthropic".to_owned(),
            model_name: "claude-sonnet-4-6".to_owned(),
            ..compact_ws.clone()
        };
        let milestone = PlannedMilestone {
            id: "m1".to_owned(),
            title: "Implement OrderPatch".to_owned(),
            description: "Implement OrderPatch in src/order_patch.py".to_owned(),
            target_files: vec!["src/order_patch.py".to_owned()],
            expected_symbols: vec!["OrderPatch".to_owned()],
            shard_index_ids: vec![],
        };
        let verified = VerifiedWorkspaceContext::default();
        let full_targets = vec![("src/order_patch.py".to_owned(), "class OrderPatch:\n    pass\n".to_owned())];

        // 1. All 4 execution modules compose directly from `crate::sisu_specs::prompts`.
        let compact_plan = build_plan_prompt(&compact_ws, &[], 4);
        let frontier_plan = build_plan_prompt(&frontier_ws, &[], 4);
        assert!(compact_plan.contains(PLAN_MODE_PROMPT));
        assert!(compact_plan.contains("markdown code fences (```)"));
        assert!(compact_plan.contains("NEVER list imported symbols"));
        assert!(frontier_plan.contains(PLAN_MODE_PROMPT));
        assert!(!frontier_plan.contains("markdown code fences (```)"));

        let build_prompt = build_milestone_prompt(&compact_ws, &milestone, &verified, &[], &[]);
        assert!(build_prompt.contains(BUILD_MODE_PROMPT));
        assert!(build_prompt.contains("<<<FILE:"));
        assert!(build_prompt.contains("<<<END_FILE>>>"));
        assert!(build_prompt.contains("markdown code fences (```)"));

        let repair_prompt = build_repair_prompt(
            &compact_ws,
            &milestone,
            1,
            3,
            EscalationLevel::LocalSlice,
            &[],
            "ValueError: boom",
            &full_targets,
            None,
            &[],
            &[],
            &[],
        );
        assert!(repair_prompt.contains("Mode: REPAIR"));
        assert!(repair_prompt.contains("<<<FILE:"));
        assert!(repair_prompt.contains("<<<END_FILE>>>"));
        assert!(repair_prompt.contains("markdown code fences (```)"));

        let judge_cfg = JudgeConfig::enabled_reusing_primary(Some("Check edge cases.".to_owned()));
        let judge_prompt = build_judge_prompt(
            &judge_cfg,
            &compact_ws,
            &milestone,
            "diff --git a/src/order_patch.py",
            &full_targets,
        );
        assert!(judge_prompt.contains(BASE_JUDGE_SYSTEM_PROMPT));
        assert!(judge_prompt.contains("Check edge cases."));

        let rev_prompt = build_revision_prompt(
            &compact_ws,
            &milestone,
            &crate::sisu_execution::judge::JudgeVerdict {
                approved: false,
                issues: vec!["Hardcoded value".to_owned()],
                suggested_revision: Some("Compute dynamically".to_owned()),
            },
            &full_targets,
        );
        assert!(rev_prompt.contains("Mode: JUDGE REVISION"));
        assert!(rev_prompt.contains("<<<FILE:"));

        // 2. `extract_json_block` parses raw valid JSON FIRST even when its string values contain
        //    triple-backtick markdown fences (which naive fence-first scanners would corrupt).
        let raw_with_embedded_fence =
            r#"{"edits":[{"path":"src/doc.py","content":"def help_text():\n    return '''```json\n{\"nested\":true}\n```'''\n"}]}"#;
        let extracted = extract_json_block(raw_with_embedded_fence).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&extracted).unwrap();
        assert_eq!(parsed["edits"][0]["path"], "src/doc.py");
        assert!(parsed["edits"][0]["content"]
            .as_str()
            .unwrap()
            .contains("```json"));

        // 3. Per-phase default `max_tokens`, Ollama default `num_ctx` (8192), and
        //    structured JSON schema scoping (enabled on Plan/Judge, disabled on Build/Repair
        //    so raw `<<<FILE: ...>>>` blocks are never constrained by JSON grammar).
        let base = std::env::temp_dir().join(format!("sisu-rig-opts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let home = SisuHome::from_dir(base.join("home")).unwrap();

        let ollama_model = ModelConfig {
            source: ModelSource::Local {
                provider: LocalProvider::Ollama,
                base_url: Some("http://localhost:11434".to_owned()),
            },
            model_name: "qwen2.5-coder:7b".to_owned(),
            temperature: Some(0.0),
            max_tokens: None,
            num_ctx: None,
        };
        let ollama_client =
            RigLlmClient::from_model_config(&ollama_model, "sys", &home).unwrap();
        assert_eq!(ollama_client.ollama_num_ctx(), Some(8192));
        assert_eq!(
            ollama_client.effective_max_tokens(&LlmRequestOptions::for_phase(ExecutionPhase::Plan)),
            Some(768)
        );
        assert_eq!(
            ollama_client.effective_max_tokens(&LlmRequestOptions::for_phase(ExecutionPhase::Build)),
            Some(2048)
        );
        assert_eq!(
            ollama_client.effective_max_tokens(&LlmRequestOptions::for_phase(ExecutionPhase::Repair)),
            Some(2048)
        );
        assert_eq!(
            ollama_client.effective_max_tokens(&LlmRequestOptions::for_phase(ExecutionPhase::Judge)),
            Some(512)
        );

        // Plan & Judge emit native Ollama `"format"` JSON Schema; Build & Repair emit NONE.
        let (plan_key, plan_schema) = ollama_client
            .structured_output_param(&LlmRequestOptions::for_phase(ExecutionPhase::Plan))
            .expect("ollama plan should emit native format schema");
        assert_eq!(plan_key, "format");
        assert_eq!(plan_schema["required"], serde_json::json!(["milestones"]));
        assert!(
            ollama_client
                .structured_output_param(&LlmRequestOptions::for_phase(ExecutionPhase::Build))
                .is_none(),
            "Build uses <<<FILE: ...>>> blocks and must NOT constrain Ollama to JSON grammar"
        );
        assert!(
            ollama_client
                .structured_output_param(&LlmRequestOptions::for_phase(ExecutionPhase::Repair))
                .is_none(),
            "Repair uses <<<FILE: ...>>> blocks and must NOT constrain Ollama to JSON grammar"
        );
        let (judge_key, judge_schema) = ollama_client
            .structured_output_param(&LlmRequestOptions::for_phase(ExecutionPhase::Judge))
            .expect("ollama judge should emit native format schema");
        assert_eq!(judge_key, "format");
        assert_eq!(judge_schema["type"], "object");

        // OpenAI-compatible local endpoint emits `"response_format"` on Plan/Judge and NONE on Build.
        let compat_model = ModelConfig {
            source: ModelSource::Local {
                provider: LocalProvider::OpenAiCompat,
                base_url: Some("http://localhost:11434/v1".to_owned()),
            },
            model_name: "qwen2.5-coder:7b".to_owned(),
            temperature: Some(0.0),
            max_tokens: None,
            num_ctx: None,
        };
        let compat_client =
            RigLlmClient::from_model_config(&compat_model, "sys", &home).unwrap();
        assert_eq!(compat_client.ollama_num_ctx(), None);
        let (compat_key, compat_rf) = compat_client
            .structured_output_param(&LlmRequestOptions::for_phase(ExecutionPhase::Plan))
            .expect("openai-compat plan should emit response_format");
        assert_eq!(compat_key, "response_format");
        assert_eq!(compat_rf["type"], "json_schema");
        assert_eq!(compat_rf["json_schema"]["name"], "sisu_milestone_plan");
        assert!(
            compat_client
                .structured_output_param(&LlmRequestOptions::for_phase(ExecutionPhase::Build))
                .is_none()
        );

        // Explicit user `max_tokens` overrides the per-phase default; Anthropic skips extra params.
        let anthropic_model = ModelConfig {
            source: ModelSource::Api {
                provider: ApiProvider::Anthropic,
                base_url: None,
                api_key: Some("sk-ant-test-key".to_owned()),
            },
            model_name: "claude-sonnet-4-6".to_owned(),
            temperature: Some(0.0),
            max_tokens: Some(4096),
            num_ctx: None,
        };
        let anthropic_client =
            RigLlmClient::from_model_config(&anthropic_model, "sys", &home).unwrap();
        assert_eq!(anthropic_client.ollama_num_ctx(), None);
        assert_eq!(
            anthropic_client
                .effective_max_tokens(&LlmRequestOptions::for_phase(ExecutionPhase::Plan)),
            Some(4096)
        );
        assert!(
            anthropic_client
                .response_format_param(&LlmRequestOptions::for_phase(ExecutionPhase::Plan))
                .is_none()
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn plan_recovers_in_one_bounded_replan_from_locked_paths_and_imported_expected_symbols() {
        let (base, project_dir, _lang, _shadow, engine) =
            setup_python_test_workspace("plan-replan", vec!["python3 -c 'pass'".to_owned()]);
        // Existing editable file imports `ConfigDict` and locally declares `Customer`.
        std::fs::write(
            project_dir.join("src/customer.py"),
            concat!(
                "from demolib import BaseRecord, ConfigDict, Field\n",
                "\n",
                "class Customer(BaseRecord):\n",
                "    customer_id: int = Field(alias='customerId')\n",
            ),
        )
        .unwrap();

        let ws_spec = load_workspace_spec(&project_dir).unwrap();
        let filter = ExecutionRunner::search_filter_for_workspace(&ws_spec);
        let planner = PlanGenerator::new(PlanConfig {
            max_milestones: 4,
            plan_top_k: 6,
            max_replan_retries: 1,
        });

        // Attempt 1 violates BOTH locked path (`tests/test_customer.py`) AND imported symbol (`ConfigDict`).
        // Attempt 2 fixes both cleanly.
        let llm = ScriptedLlm::new(vec![
            r#"{
                "milestones": [
                    {
                        "id": "m1",
                        "title": "Update Customer",
                        "description": "Fix Customer config",
                        "target_files": ["src/customer.py", "tests/test_customer.py"],
                        "expected_symbols": ["ConfigDict"],
                        "shard_index_ids": ["demo:1.0:base_record:01"]
                    }
                ]
            }"#,
            r#"{
                "milestones": [
                    {
                        "id": "m1",
                        "title": "Update Customer",
                        "description": "Fix Customer config",
                        "target_files": ["src/customer.py"],
                        "expected_symbols": ["Customer"],
                        "shard_index_ids": ["demo:1.0:base_record:01"]
                    }
                ]
            }"#,
        ]);

        let mut state = load_workspace_state(&project_dir).unwrap();
        let plan = planner
            .generate_and_validate(&project_dir, &ws_spec, &filter, &engine, &llm, &mut state)
            .await
            .expect("1-shot bounded re-plan should recover cleanly");

        assert_eq!(plan.replan_attempts, 1);
        assert_eq!(plan.milestones.len(), 1);
        assert_eq!(plan.milestones[0].target_files, vec!["src/customer.py"]);
        assert_eq!(plan.milestones[0].expected_symbols, vec!["Customer"]);

        // Re-plan prompt must feed back the exact gate violations and local declaration suggestion.
        let prompts = llm.prompts();
        assert_eq!(prompts.len(), 2);
        assert!(prompts[1].contains("tests/test_customer.py"));
        assert!(prompts[1].contains("imported symbol 'ConfigDict'"));
        assert!(prompts[1].contains("Customer"));

        // When BOTH attempts fail the gate, `state.toml` must persist terminal `last_failed_phase = "plan"`.
        let always_bad_llm = ScriptedLlm::new(vec![
            r#"{"milestones":[{"id":"m1","title":"Bad","target_files":["tests/locked.py"],"expected_symbols":["X"]}]}"#,
            r#"{"milestones":[{"id":"m1","title":"Still bad","target_files":["tests/locked.py"],"expected_symbols":["X"]}]}"#,
        ]);
        let mut fail_state = load_workspace_state(&project_dir).unwrap();
        let err = planner
            .generate_and_validate(
                &project_dir,
                &ws_spec,
                &filter,
                &engine,
                &always_bad_llm,
                &mut fail_state,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("plan gate rejected"));

        let reloaded = load_workspace_state(&project_dir).unwrap();
        assert_eq!(reloaded.last_failed_phase.as_deref(), Some("plan"));
        assert!(reloaded
            .last_error
            .as_deref()
            .unwrap_or_default()
            .contains("tests/locked.py"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn multi_clause_plan_lookup_surfaces_secondary_clause_requirements_in_top_6() {
        use crate::sisu_execution::plan::{extract_goal_clauses, multi_clause_plan_lookup};

        let mut engine = SisuSearchEngine::open_in_memory().unwrap();
        // Pack where alias & sentinel records heavily outnumber the duration/interval record.
        let pack = r#"
{"index_id":"lib:1.0:alias_01","pack_id":"python_lib_1_0","language":"python","framework":"lib","version":"1.0","kind":"recipe","topic":"alias","symbol":"validate_by_name","description":"Accept field name and wire alias orderId on OrderPatch with precedence.","helper":"Set validate_by_name=True and validate_by_alias=True.","code":"cfg = Config(validate_by_name=True, validate_by_alias=True)","error_tags":["ValidationError"],"related_ids":[]}
{"index_id":"lib:1.0:alias_02","pack_id":"python_lib_1_0","language":"python","framework":"lib","version":"1.0","kind":"recipe","topic":"alias","symbol":"validation_schema_alias","description":"Emit wire alias orderId in validation JSON schema when by_alias=True.","helper":"Pass by_alias=True to model_json_schema.","code":"OrderPatch.model_json_schema(by_alias=True)","error_tags":[],"related_ids":[]}
{"index_id":"lib:1.0:alias_03","pack_id":"python_lib_1_0","language":"python","framework":"lib","version":"1.0","kind":"recipe","topic":"alias","symbol":"serialize_by_alias","description":"Serialize wire alias orderId in dump output when by_alias=True.","helper":"Set serialize_by_alias=True.","code":"cfg = Config(serialize_by_alias=True)","error_tags":[],"related_ids":[]}
{"index_id":"lib:1.0:alias_04","pack_id":"python_lib_1_0","language":"python","framework":"lib","version":"1.0","kind":"gotcha","topic":"alias","symbol":"both_alias_flags_false","description":"Setting validate_by_alias=False and validate_by_name=False raises error for wire alias.","helper":"Keep at least one alias flag True.","code":"cfg = Config(validate_by_name=True)","error_tags":["ConfigError"],"related_ids":[]}
{"index_id":"lib:1.0:sentinel_01","pack_id":"python_lib_1_0","language":"python","framework":"lib","version":"1.0","kind":"symbol","topic":"sentinel","symbol":"MISSING","description":"Public missing sentinel distinguishes omitted field from explicit None in model_dump.","helper":"Import MISSING sentinel directly.","code":"nickname: str | None = MISSING","error_tags":[],"related_ids":[]}
{"index_id":"lib:1.0:sentinel_02","pack_id":"python_lib_1_0","language":"python","framework":"lib","version":"1.0","kind":"recipe","topic":"sentinel","symbol":"missing_union","description":"Combine public missing sentinel with optional None field constraints in OrderPatch.","helper":"Annotate field with MISSING default.","code":"nickname: Annotated[str | None, Field()] = MISSING","error_tags":[],"related_ids":[]}
{"index_id":"lib:1.0:sentinel_03","pack_id":"python_lib_1_0","language":"python","framework":"lib","version":"1.0","kind":"gotcha","topic":"sentinel","symbol":"missing_dump","description":"Omitted field with public missing sentinel is omitted from model_dump unlike explicit None.","helper":"Use MISSING instead of None default.","code":"m.model_dump()","error_tags":[],"related_ids":[]}
{"index_id":"lib:1.0:duration_multiple:01","pack_id":"python_lib_1_0","language":"python","framework":"lib","version":"1.0","kind":"recipe","topic":"duration","symbol":"timedelta_multiple_of","description":"Enforce timedelta durations as exact multiples of a step via native field validation.","helper":"Use Field(multiple_of=timedelta(seconds=5)) on timedelta fields.","code":"poll_interval: timedelta = Field(default=timedelta(seconds=5), multiple_of=timedelta(seconds=5))","error_tags":["multiple_of"],"related_ids":[]}
"#;
        engine.ingest_jsonl_str(pack, Some("lib.jsonl")).unwrap();

        let goal = concat!(
            "Implement OrderPatch in src/order_patch.py: ",
            "(1) order_id: int must use wire alias \"orderId\", accept input by either Python field name or wire alias, and emit \"orderId\" in validation JSON schema when by_alias=True. ",
            "(2) nickname must distinguish an omitted field from an explicit None value using the public missing sentinel and omit unset fields from model_dump(). ",
            "(3) poll_interval: timedelta (default 5 seconds) must enforce that durations are exact multiples of 5 seconds via native field validation. ",
            "Do not modify tests/test_patch_api.py."
        );

        let clauses = extract_goal_clauses(goal);
        assert_eq!(clauses.len(), 3);
        assert!(clauses[2].contains("poll_interval"));
        assert!(!clauses[2].contains("Do not modify"));

        let filter = SearchFilter::for_pack("python_lib_1_0");
        let (hits, log_ids) = multi_clause_plan_lookup(goal, &filter, &engine, 6).unwrap();
        assert_eq!(hits.len(), 6);
        assert_eq!(log_ids.len(), 4); // 1 full goal + 3 clauses

        let ids: Vec<&str> = hits.iter().map(|h| h.index_id.as_str()).collect();
        assert!(
            ids.contains(&"lib:1.0:duration_multiple:01"),
            "secondary clause (3) duration recipe must surface in top-6 hits; got: {ids:?}"
        );
        assert!(ids.iter().any(|id| id.starts_with("lib:1.0:alias_")));
        assert!(ids.iter().any(|id| id.starts_with("lib:1.0:sentinel_")));
    }

    #[tokio::test]
    async fn plan_only_symbol_mismatch_with_passing_verifier_preserves_passing_code_without_destructive_repair() {
        // Case 1: Imported symbol in `expected_symbols` while verify_cmds pass (exit 0) ->
        // reconciles to real local declaration and preserves passing code with ZERO repair calls.
        let (base, project_dir, lang, shadow, engine) = setup_python_test_workspace(
            "plan-only-import-reconcile",
            vec!["python3 tests/test_customer.py".to_owned()],
        );
        std::fs::write(
            project_dir.join("src/customer.py"),
            concat!(
                "class BaseRecord:\n    pass\n",
                "def make_cfg(**kw):\n    return kw\n",
                "class Customer(BaseRecord):\n    cfg = make_cfg(bad=True)\n",
            ),
        )
        .unwrap();
        std::fs::write(
            project_dir.join("src/helpers.py"),
            "def ConfigDict(**kw):\n    return kw\n",
        )
        .unwrap();
        std::fs::write(
            project_dir.join("tests/test_customer.py"),
            concat!(
                "import sys\n",
                "sys.path.insert(0, 'src')\n",
                "from customer import Customer\n",
                "assert Customer.cfg == {'validate_by_name': True, 'validate_by_alias': True}\n",
            ),
        )
        .unwrap();
        shadow.snapshot("seed customer").unwrap();

        let ws_spec = load_workspace_spec(&project_dir).unwrap();
        let filter = ExecutionRunner::search_filter_for_workspace(&ws_spec);
        let state = load_workspace_state(&project_dir).unwrap();

        let plan = MilestonePlan {
            goal: ws_spec.goal.clone(),
            milestones: vec![PlannedMilestone {
                id: "m1".to_owned(),
                title: "Fix Customer config".to_owned(),
                description: "Update Customer config".to_owned(),
                target_files: vec!["src/customer.py".to_owned()],
                // Planner erroneously listed imported `ConfigDict` instead of local `Customer`.
                expected_symbols: vec!["ConfigDict".to_owned()],
                shard_index_ids: vec![],
            }],
            retrieved_plan_hits: vec![],
            plan_log_ids: vec![],
            replan_attempts: 0,
        };

        let passing_source = concat!(
            "from helpers import ConfigDict\n\n",
            "class Customer:\n",
            "    cfg = ConfigDict(validate_by_name=True, validate_by_alias=True)\n",
        );
        let build_resp = serde_json::json!({
            "edits": [{ "path": "src/customer.py", "content": passing_source }]
        })
        .to_string();
        // Only ONE scripted response: if repair were invoked, ScriptedLlm would error out!
        let llm = ScriptedLlm::new(vec![&build_resp]);

        let runner = ExecutionRunner::new(ExecutionConfig::default());
        let report = runner
            .run_with_plan(
                &project_dir,
                &ws_spec,
                &lang,
                &filter,
                plan,
                &engine,
                &llm,
                None,
                state,
            )
            .await
            .unwrap();

        assert!(report.all_passed);
        assert!(report.milestone_runs[0].repair_outcome.is_none());
        assert_eq!(report.milestone_runs[0].milestone.expected_symbols, vec!["Customer"]);
        assert_eq!(
            std::fs::read_to_string(project_dir.join("src/customer.py")).unwrap(),
            passing_source
        );

        // Case 2: Non-imported missing symbol in `expected_symbols` while verify_cmds pass (exit 0) ->
        // must NOT overwrite passing code via destructive repair rewrites.
        let plan2 = MilestonePlan {
            goal: ws_spec.goal.clone(),
            milestones: vec![PlannedMilestone {
                id: "m2".to_owned(),
                title: "Add extra check".to_owned(),
                description: "Touch customer".to_owned(),
                target_files: vec!["src/customer.py".to_owned()],
                expected_symbols: vec!["UnrelatedHallucinatedLocal".to_owned()],
                shard_index_ids: vec![],
            }],
            retrieved_plan_hits: vec![],
            plan_log_ids: vec![],
            replan_attempts: 0,
        };
        let passing_source_v2 = format!("{passing_source}\ndef ok_helper() -> bool:\n    return True\n");
        let build_resp2 = serde_json::json!({
            "edits": [{ "path": "src/customer.py", "content": passing_source_v2 }]
        })
        .to_string();
        let llm2 = ScriptedLlm::new(vec![&build_resp2]);
        let state2 = load_workspace_state(&project_dir).unwrap();

        let report2 = runner
            .run_with_plan(
                &project_dir,
                &ws_spec,
                &lang,
                &filter,
                plan2,
                &engine,
                &llm2,
                None,
                state2,
            )
            .await
            .unwrap();

        assert!(!report2.all_passed);
        assert!(report2.milestone_runs[0].repair_outcome.is_none());
        // Passing file on disk MUST remain intact (NOT wiped or overwritten!).
        assert_eq!(
            std::fs::read_to_string(project_dir.join("src/customer.py")).unwrap(),
            passing_source_v2
        );
        let reloaded = load_workspace_state(&project_dir).unwrap();
        assert_eq!(reloaded.last_failed_phase.as_deref(), Some("checker"));
        assert!(reloaded
            .last_error
            .as_deref()
            .unwrap_or_default()
            .contains("preserved passing code"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn terminal_failed_state_persisted_on_build_parse_error_and_repair_diagnostics_logged() {
        // Case 1: Build LLM emits unparseable prose (reproducing Scenario A's truncated/malformed Build).
        let (base, project_dir, lang, _shadow, engine) = setup_python_test_workspace(
            "terminal-build-fail",
            vec!["python3 -c 'pass'".to_owned()],
        );

        let llm_malformed_build = ScriptedLlm::new(vec![
            r#"{
                "milestones": [
                    {
                        "id": "m1",
                        "title": "Create module",
                        "description": "Write src/app.py",
                        "target_files": ["src/app.py"],
                        "expected_symbols": ["compute"],
                        "shard_index_ids": []
                    }
                ]
            }"#,
            "Sorry, here is an explanation without any JSON object at all...",
        ]);

        let runner = ExecutionRunner::new(ExecutionConfig::default());
        let err = runner
            .run(&project_dir, &lang, &engine, &llm_malformed_build, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("could not locate <<<FILE:"));
        assert!(err.to_string().contains("raw response (63 bytes)"));
        assert!(err.to_string().contains("Sorry, here is an explanation"));

        // Reload `.sisu/state.toml` from disk: MUST be terminal `failed` (NEVER left `in_progress`)
        // and carry the bounded raw response preview in `last_error`.
        let persisted = load_workspace_state(&project_dir).unwrap();
        assert_eq!(persisted.current_milestone, None);
        assert_eq!(persisted.last_failed_phase.as_deref(), Some("build"));
        let last_err = persisted.last_error.as_deref().unwrap_or_default();
        assert!(last_err.contains("could not locate <<<FILE:"));
        assert!(last_err.contains("raw response (63 bytes)"));
        assert!(last_err.contains("Sorry, here is an explanation"));
        let m1 = persisted.milestone("m1").expect("m1 record should exist");
        assert_eq!(m1.status, MilestoneStatus::Failed);
        assert_eq!(m1.last_failed_phase.as_deref(), Some("build"));

        // Case 2: Repair attempts fail (malformed JSON + syntax error) -> rollback + persisted
        // per-attempt `repair_diagnostics` in `.sisu/state.toml`.
        let (base2, project_dir2, lang2, shadow2, engine2) = setup_python_test_workspace(
            "repair-diags",
            vec!["python3 tests/test_math.py".to_owned()],
        );
        std::fs::write(
            project_dir2.join("tests/test_math.py"),
            "import sys\nsys.path.insert(0, 'src')\nimport math_ops\nassert math_ops.double(3) == 6\n",
        )
        .unwrap();
        shadow2.snapshot("seed math test").unwrap();

        let llm_repair_fail = ScriptedLlm::new(vec![
            // Plan
            r#"{"milestones":[{"id":"m1","title":"Implement double","target_files":["src/math_ops.py"],"expected_symbols":["double"],"shard_index_ids":[]}]}"#,
            // Build (wrong math -> fails verify cmd)
            r#"{"edits":[{"path":"src/math_ops.py","content":"def double(x: int) -> int:\n    return x + 1\n"}]}"#,
            // Repair attempt 1: malformed JSON
            "not valid json at all",
            // Repair attempt 2: broken Python syntax (caught by Tree-sitter syntax precheck)
            r#"{"edits":[{"path":"src/math_ops.py","content":"def double(x: int) -> int:\n    return x * (\n"}]}"#,
        ]);

        let cfg = ExecutionConfig {
            repair: RepairConfig {
                max_retries: 2,
                ..RepairConfig::default()
            },
            ..ExecutionConfig::default()
        };
        let report2 = ExecutionRunner::new(cfg)
            .run(&project_dir2, &lang2, &engine2, &llm_repair_fail, None)
            .await
            .unwrap();

        assert!(!report2.all_passed);
        let persisted2 = load_workspace_state(&project_dir2).unwrap();
        assert_eq!(persisted2.current_milestone, None);
        assert_eq!(persisted2.last_failed_phase.as_deref(), Some("repair"));
        let m1_2 = persisted2.milestone("m1").unwrap();
        assert_eq!(m1_2.status, MilestoneStatus::RolledBack);
        assert_eq!(m1_2.repair_diagnostics.len(), 2);
        assert!(!m1_2.repair_diagnostics[0].parse_ok);
        let repair_parse_err = m1_2.repair_diagnostics[0]
            .parse_error
            .as_deref()
            .unwrap_or_default();
        assert!(repair_parse_err.contains("raw response (21 bytes)"));
        assert!(repair_parse_err.contains("not valid json at all"));
        assert!(m1_2.repair_diagnostics[1].parse_ok);
        assert!(m1_2.repair_diagnostics[1].syntax_precheck_failed);
        assert!(!m1_2.repair_diagnostics[1].gate_failures.is_empty());

        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&base2);
    }

    #[test]
    fn delimited_file_blocks_parse_raw_code_eof_multi_file_and_json_fallback() {
        // 1. Multi-file raw blocks with unescaped quotes, backslashes, and docstrings containing ```
        let multi_raw = concat!(
            "<<<FILE: src/patch_model.py>>>\n",
            "from datetime import timedelta\n",
            "\n",
            "def render_doc() -> str:\n",
            "    \"\"\"Example:\n",
            "    ```json\n",
            "    {\"orderId\": 42, \"note\": \"escaped\\nline\"}\n",
            "    ```\n",
            "    \"\"\"\n",
            "    return \"orderId\"\n",
            "<<<END_FILE>>>\n",
            "<<<FILE: \"src/helpers.py\">>>\n",
            "def step_seconds() -> int:\n",
            "    return 5\n",
            "<<<END_FILE>>>\n",
        );
        let edits = parse_edit_batch_response(multi_raw).unwrap();
        assert_eq!(edits.len(), 2);
        assert_eq!(edits[0].path, "src/patch_model.py");
        assert!(edits[0].content.contains("{\"orderId\": 42, \"note\": \"escaped\\nline\"}"));
        assert!(edits[0].content.contains("```json"));
        assert_eq!(edits[1].path, "src/helpers.py");
        assert_eq!(edits[1].content, "def step_seconds() -> int:\n    return 5\n");

        // 2. Gracefully capture a trailing block running to EOF when `<<<END_FILE>>>` is omitted.
        let eof_raw = concat!(
            "<<<FILE: src/order_patch.py>>>\n",
            "class OrderPatch:\n",
            "    order_id: int = 1\n",
        );
        let eof_edits = parse_edit_batch_response(eof_raw).unwrap();
        assert_eq!(eof_edits.len(), 1);
        assert_eq!(eof_edits[0].path, "src/order_patch.py");
        assert_eq!(
            eof_edits[0].content,
            "class OrderPatch:\n    order_id: int = 1\n"
        );

        // 3. Unwrap a single accidental outer markdown fence inside a `<<<FILE: ...>>>` block.
        let fenced_inside = concat!(
            "<<<FILE: src/fenced.py>>>\n",
            "```python\n",
            "def ok() -> bool:\n",
            "    return True\n",
            "```\n",
            "<<<END_FILE>>>\n",
        );
        let fenced_edits = parse_edit_batch_response(fenced_inside).unwrap();
        assert_eq!(fenced_edits.len(), 1);
        assert_eq!(
            fenced_edits[0].content,
            "def ok() -> bool:\n    return True\n"
        );

        // 4. Fallback to JSON edits on the EXACT same response string when no `<<<FILE: ...>>>`
        //    marker is present (no extra LLM call).
        let json_only = r#"{"edits":[{"path":"src/fallback.py","content":"def fallback() -> int:\n    return 7\n"}]}"#;
        let json_edits = parse_edit_batch_response(json_only).unwrap();
        assert_eq!(json_edits.len(), 1);
        assert_eq!(json_edits[0].path, "src/fallback.py");
        assert_eq!(json_edits[0].content, "def fallback() -> int:\n    return 7\n");
    }

    #[test]
    fn raw_response_preview_is_bounded_utf8_safe_and_attached_to_parse_errors() {
        // Long response with multi-byte UTF-8 characters on both ends (no panics on char boundaries!).
        let head_marker = "HEAD_MARKER_αβγ_";
        let tail_marker = "_TAIL_MARKER_🚀_END";
        let long_raw = format!(
            "{head_marker}{}{tail_marker}",
            "x\n".repeat(1000)
        );
        let preview = format_raw_response_preview(&long_raw);
        assert!(preview.contains(&format!("raw response ({} bytes)", long_raw.len())));
        assert!(preview.contains(head_marker));
        assert!(preview.contains(tail_marker));
        assert!(preview.contains("[omitted "));
        // Bounded: head + tail (<= 600 chars, escaped newlines up to 2x) + framing stays compact.
        assert!(preview.len() < 1500, "preview was unexpectedly large: {}", preview.len());

        // Attached to parse_edit_batch_response failure.
        let err = parse_edit_batch_response(&long_raw).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains(head_marker));
        assert!(msg.contains(tail_marker));
        assert!(msg.contains(&format!("{} bytes", long_raw.len())));

        // Attached to extract_json_block failure and empty response failure.
        let json_err = extract_json_block(&long_raw).unwrap_err().to_string();
        assert!(json_err.contains(head_marker));
        assert!(json_err.contains(tail_marker));
        let empty_err = parse_edit_batch_response("   ").unwrap_err().to_string();
        assert!(empty_err.contains("raw response (3 bytes)"));
    }

    #[tokio::test]
    async fn build_and_repair_execute_end_to_end_with_delimited_file_blocks_and_json_fallback() {
        let (base, project_dir, lang, shadow, engine) = setup_python_test_workspace(
            "delimited-e2e",
            vec!["python3 tests/test_patch.py".to_owned()],
        );
        std::fs::write(
            project_dir.join("tests/test_patch.py"),
            concat!(
                "import sys\n",
                "sys.path.insert(0, 'src')\n",
                "from patch_api import format_payload, compute_step\n",
                "assert format_payload('a\"b') == '{\"val\": \"a\\\\\"b\"}'\n",
                "assert compute_step(3) == 15\n",
            ),
        )
        .unwrap();
        shadow.snapshot("seed patch test").unwrap();

        let llm = ScriptedLlm::new(vec![
            // 1. Plan (JSON)
            r#"{
                "milestones": [
                    {
                        "id": "m1",
                        "title": "Implement patch_api",
                        "description": "Write format_payload and compute_step in src/patch_api.py",
                        "target_files": ["src/patch_api.py"],
                        "expected_symbols": ["format_payload", "compute_step"],
                        "shard_index_ids": []
                    }
                ]
            }"#,
            // 2. Build (raw <<<FILE: ...>>> block with quotes/backslashes and a deliberate bug in compute_step)
            concat!(
                "<<<FILE: src/patch_api.py>>>\n",
                "import json\n",
                "\n",
                "def format_payload(v: str) -> str:\n",
                "    return json.dumps({\"val\": v})\n",
                "\n",
                "def compute_step(n: int) -> int:\n",
                "    return n * 4\n",
                "<<<END_FILE>>>\n",
            ),
            // 3. Repair (raw <<<FILE: ...>>> block WITHOUT <<<END_FILE>>> -> EOF completion fixes bug!)
            concat!(
                "<<<FILE: src/patch_api.py>>>\n",
                "import json\n",
                "\n",
                "def format_payload(v: str) -> str:\n",
                "    return json.dumps({\"val\": v})\n",
                "\n",
                "def compute_step(n: int) -> int:\n",
                "    return n * 5\n",
            ),
        ]);

        let report = ExecutionRunner::new(ExecutionConfig::default())
            .run(&project_dir, &lang, &engine, &llm, None)
            .await
            .unwrap();

        assert!(report.all_passed);
        assert_eq!(report.milestone_runs.len(), 1);
        assert!(report.milestone_runs[0].repair_outcome.as_ref().unwrap().recovered);
        let written = std::fs::read_to_string(project_dir.join("src/patch_api.py")).unwrap();
        assert!(written.contains("return json.dumps({\"val\": v})"));
        assert!(written.contains("return n * 5"));

        // Second run on same workspace verifies JSON fallback on Build works without any LLM retry.
        let llm_json_fallback = ScriptedLlm::new(vec![
            r#"{
                "milestones": [
                    {
                        "id": "m2",
                        "title": "Add helper comment",
                        "description": "Add helper_ok in src/patch_api.py",
                        "target_files": ["src/patch_api.py"],
                        "expected_symbols": ["format_payload", "compute_step", "helper_ok"],
                        "shard_index_ids": []
                    }
                ]
            }"#,
            r#"{"edits":[{"path":"src/patch_api.py","content":"import json\n\ndef format_payload(v: str) -> str:\n    return json.dumps({\"val\": v})\n\ndef compute_step(n: int) -> int:\n    return n * 5\n\ndef helper_ok() -> bool:\n    return True\n"}]}"#,
        ]);

        let report2 = ExecutionRunner::new(ExecutionConfig::default())
            .run(&project_dir, &lang, &engine, &llm_json_fallback, None)
            .await
            .unwrap();
        assert!(report2.all_passed);
        assert!(report2.milestone_runs[0].repair_outcome.is_none());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn fenced_markdown_with_preceding_file_path_parses_cleanly_without_delimited_markers() {
        // 1. Multi-file markdown fences with `File:`, backticked path across blank line,
        //    heading `###`, fence info `python:path`, and indented ```json docstring preserved!
        let md_response = concat!(
            "Here are the updated files:\n\n",
            "File: src/order_patch.py\n",
            "```python\n",
            "def render_example() -> str:\n",
            "    \"\"\"Docstring:\n",
            "    ```json\n",
            "    {\"orderId\": 1}\n",
            "    ```\n",
            "    \"\"\"\n",
            "    return \"ok\"\n",
            "```\n\n",
            "`src/helpers.rs`:\n\n",
            "```rust\n",
            "pub fn double(x: i32) -> i32 {\n",
            "    x * 2\n",
            "}\n",
            "```\n\n",
            "### src/types.ts\n",
            "```ts\n",
            "export const STEP = 5;\n",
            "```\n\n",
            "```python:src/inline_path.py\n",
            "VALUE = 42\n",
            "```\n",
        );

        let edits = parse_edit_batch_response(md_response).unwrap();
        assert_eq!(edits.len(), 4);
        assert_eq!(edits[0].path, "src/order_patch.py");
        assert!(edits[0].content.contains("{\"orderId\": 1}"));
        assert!(edits[0].content.contains("```json"));
        assert!(edits[0].content.contains("return \"ok\""));
        assert_eq!(edits[1].path, "src/helpers.rs");
        assert!(edits[1].content.contains("pub fn double"));
        assert_eq!(edits[2].path, "src/types.ts");
        assert_eq!(edits[2].content, "export const STEP = 5;\n");
        assert_eq!(edits[3].path, "src/inline_path.py");
        assert_eq!(edits[3].content, "VALUE = 42\n");

        // 2. Unclosed trailing path-labeled markdown fence running to EOF still parses cleanly.
        let eof_fence = "File: `src/truncated.py`\n```python\ndef partial() -> int:\n    return 9\n";
        let eof_edits = parse_edit_batch_response(eof_fence).unwrap();
        assert_eq!(eof_edits.len(), 1);
        assert_eq!(eof_edits[0].path, "src/truncated.py");
        assert_eq!(eof_edits[0].content, "def partial() -> int:\n    return 9\n");

        // 3. Real `.json` target file inside a path-labeled ```json fence is extracted cleanly
        //    (does not collide with edit-batch JSON).
        let json_target = "File: config/settings.json\n```json\n{\"debug\": true, \"retries\": 3}\n```\n";
        let json_target_edits = parse_edit_batch_response(json_target).unwrap();
        assert_eq!(json_target_edits.len(), 1);
        assert_eq!(json_target_edits[0].path, "config/settings.json");
        assert!(json_target_edits[0].content.contains("\"debug\": true"));

        // 4. Negative check: version strings (`v2.14`) and dotted symbols (`pkg.BaseModel`)
        //    in prose before an unlabeled fence must NOT be misidentified as target file paths,
        //    and failure must retain the bounded raw response preview.
        let unlabeled = "Using v2.14 and pkg.BaseModel here:\n```python\nx = 1\n```\n";
        let err = parse_edit_batch_response(unlabeled).unwrap_err().to_string();
        assert!(err.contains("could not locate <<<FILE:"));
        assert!(err.contains("raw response ("));
        assert!(err.contains("Using v2.14"));
    }

    #[test]
    fn direct_file_map_json_and_edits_array_fallback_parse_without_extra_calls() {
        // 1. Raw direct file-map JSON (`{"path": "content"}`).
        let raw_map = r#"{"src/a.py": "def a() -> int:\n    return 1\n", "src/b.py": "def b() -> int:\n    return 2\n"}"#;
        let edits = parse_edit_batch_response(raw_map).unwrap();
        assert_eq!(edits.len(), 2);
        assert_eq!(edits[0].path, "src/a.py");
        assert_eq!(edits[0].content, "def a() -> int:\n    return 1\n");
        assert_eq!(edits[1].path, "src/b.py");
        assert_eq!(edits[1].content, "def b() -> int:\n    return 2\n");

        // 2. Direct file-map JSON wrapped inside ```json fence even when prose mentions a file path.
        let fenced_map = concat!(
            "Updated `src/a.py`:\n",
            "```json\n",
            "{\"src/a.py\": \"def a() -> int:\\n    return 10\\n\"}\n",
            "```\n",
        );
        let fenced_map_edits = parse_edit_batch_response(fenced_map).unwrap();
        assert_eq!(fenced_map_edits.len(), 1);
        assert_eq!(fenced_map_edits[0].path, "src/a.py");
        assert_eq!(fenced_map_edits[0].content, "def a() -> int:\n    return 10\n");

        // 3. Standard `{"edits": [...]}` wrapped in ```json preceded by a file mention must NOT
        //    be hijacked by Pass 2 — Pass 3 must deserialize the actual edit contents!
        let fenced_edits_json = concat!(
            "File: src/app.py\n",
            "```json\n",
            "{\"edits\": [{\"path\": \"src/app.py\", \"content\": \"def run() -> int:\\n    return 5\\n\"}]}\n",
            "```\n",
        );
        let parsed_edits = parse_edit_batch_response(fenced_edits_json).unwrap();
        assert_eq!(parsed_edits.len(), 1);
        assert_eq!(parsed_edits[0].path, "src/app.py");
        assert_eq!(parsed_edits[0].content, "def run() -> int:\n    return 5\n");

        // 4. Non-file-map JSON object (e.g. `{"error": "cannot comply"}`) MUST fail with preview,
        //    never silently creating a file named `"error"`.
        let non_file_json = r#"{"error": "cannot comply", "status": "failed"}"#;
        let err = parse_edit_batch_response(non_file_json).unwrap_err().to_string();
        assert!(err.contains("failed to deserialize file edit JSON"));
        assert!(err.contains("raw response ("));
        assert!(err.contains("cannot comply"));
    }

    #[tokio::test]
    async fn multipass_edit_fallbacks_work_end_to_end_in_build_and_repair_with_zero_extra_llm_calls() {
        let (base, project_dir, lang, shadow, engine) = setup_python_test_workspace(
            "multipass-fallback-e2e",
            vec!["python3 tests/test_calc.py".to_owned()],
        );
        std::fs::write(
            project_dir.join("tests/test_calc.py"),
            concat!(
                "import sys\n",
                "sys.path.insert(0, 'src')\n",
                "from calc import triple\n",
                "assert triple(4) == 12\n",
            ),
        )
        .unwrap();
        shadow.snapshot("seed calc test").unwrap();

        // Exactly 3 scripted responses (1 Plan + 1 Build + 1 Repair): any extra LLM call would fail!
        let llm = ScriptedLlm::new(vec![
            // Plan (JSON)
            r#"{
                "milestones": [
                    {
                        "id": "m1",
                        "title": "Implement triple",
                        "description": "Implement triple in src/calc.py",
                        "target_files": ["src/calc.py"],
                        "expected_symbols": ["triple"],
                        "shard_index_ids": []
                    }
                ]
            }"#,
            // Build (Pass 2: markdown fence preceded by `File: src/calc.py`, deliberate bug `x * 2`)
            "File: src/calc.py\n```python\ndef triple(x: int) -> int:\n    return x * 2\n```\n",
            // Repair (Pass 3: direct file-map JSON `{"src/calc.py": "..."}`, fixes to `x * 3`)
            r#"{"src/calc.py": "def triple(x: int) -> int:\n    return x * 3\n"}"#,
        ]);

        let report = ExecutionRunner::new(ExecutionConfig::default())
            .run(&project_dir, &lang, &engine, &llm, None)
            .await
            .unwrap();

        assert!(report.all_passed);
        assert!(report.milestone_runs[0].repair_outcome.as_ref().unwrap().recovered);

        // Verify ZERO extra LLM calls occurred (exact 3 calls: Plan, Build, Repair).
        let prompts = llm.prompts();
        assert_eq!(prompts.len(), 3);

        // Verify Build & Repair prompts present ONE clear primary contract (`<<<FILE: ...>>>`),
        // not inviting models to choose between multiple formats.
        assert!(prompts[1].contains("<<<FILE:"));
        assert!(!prompts[1].contains("\"edits\""));
        assert!(prompts[2].contains("<<<FILE:"));
        assert!(!prompts[2].contains("\"edits\""));

        let written = std::fs::read_to_string(project_dir.join("src/calc.py")).unwrap();
        assert_eq!(written, "def triple(x: int) -> int:\n    return x * 3\n");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn repair_retry_prompts_surface_anti_repeat_guidance_on_duplicate_and_same_error_and_preserve_rollback_diagnostics() {
        // Case A: Build produces a non-callable `@property` where tests call `svc.summary()`.
        // - Repair Attempt 1 repeats Build's exact file -> caught immediately via `failed_hashes` dedup!
        // - Repair Attempt 2 makes a distinct edit that STILL keeps `@property` (same TypeError signature!).
        // - Repair Attempt 3 receives BOTH failed hashes, exact prior gate failures, and strategy-shift
        //   guidance, then fixes `summary()` into a real callable method and passes!
        let (base, project_dir, lang, shadow, engine) = setup_python_test_workspace(
            "repair-stagnation-recover",
            vec!["python3 tests/test_svc.py".to_owned()],
        );
        std::fs::write(
            project_dir.join("tests/test_svc.py"),
            concat!(
                "import sys\n",
                "sys.path.insert(0, 'src')\n",
                "from svc import Service\n",
                "assert Service(7).summary() == {'value': 7}\n",
            ),
        )
        .unwrap();
        shadow.snapshot("seed svc test").unwrap();

        let build_bad = concat!(
            "<<<FILE: src/svc.py>>>\n",
            "class Service:\n",
            "    def __init__(self, value: int):\n",
            "        self.value = value\n",
            "\n",
            "    @property\n",
            "    def summary(self) -> dict:\n",
            "        return {'value': self.value}\n",
            "<<<END_FILE>>>\n",
        );
        let repair_2_same_error = concat!(
            "<<<FILE: src/svc.py>>>\n",
            "class Service:\n",
            "    def __init__(self, value: int):\n",
            "        self.value = value\n",
            "\n",
            "    @property\n",
            "    def summary(self) -> dict:\n",
            "        return {'value': int(self.value)}\n",
            "<<<END_FILE>>>\n",
        );
        let repair_3_fixed = concat!(
            "<<<FILE: src/svc.py>>>\n",
            "class Service:\n",
            "    def __init__(self, value: int):\n",
            "        self.value = value\n",
            "\n",
            "    def summary(self) -> dict:\n",
            "        return {'value': self.value}\n",
            "<<<END_FILE>>>\n",
        );

        let build_hash = compute_patch_hash(&parse_edit_batch_response(build_bad).unwrap());
        let repair2_hash =
            compute_patch_hash(&parse_edit_batch_response(repair_2_same_error).unwrap());

        let llm = ScriptedLlm::new(vec![
            r#"{
                "milestones": [{
                    "id": "m1",
                    "title": "Implement Service.summary",
                    "description": "Implement callable Service.summary() in src/svc.py",
                    "target_files": ["src/svc.py"],
                    "expected_symbols": ["Service", "Service.summary"],
                    "shard_index_ids": []
                }]
            }"#,
            build_bad,
            // Repair Attempt 1: repeats Build's exact failing file -> caught as duplicate!
            build_bad,
            // Repair Attempt 2: different hash, still hits same TypeError (`'dict' object is not callable`).
            repair_2_same_error,
            // Repair Attempt 3: changes strategy and removes `@property` -> passes!
            repair_3_fixed,
        ]);

        let report = ExecutionRunner::new(ExecutionConfig::default())
            .run(&project_dir, &lang, &engine, &llm, None)
            .await
            .unwrap();

        assert!(report.all_passed);
        let repair = report.milestone_runs[0].repair_outcome.as_ref().unwrap();
        assert!(repair.recovered);
        assert_eq!(repair.attempts.len(), 3);
        assert!(repair.attempts[0].skipped_duplicate);
        assert!(!repair.attempts[1].skipped_duplicate);
        assert!(!repair.attempts[1].checker_passed);
        assert!(repair.attempts[2].checker_passed);

        let prompts = llm.prompts();
        // prompts: [0]=Plan, [1]=Build, [2]=Repair1, [3]=Repair2, [4]=Repair3
        assert_eq!(prompts.len(), 5);
        // Repair Attempt 1 already surfaces the failed Build patch hash and targeted error anchors!
        assert!(prompts[2].contains(&build_hash));
        assert!(prompts[2].contains("ANTI-REPEAT & STRATEGY-SHIFT GUIDANCE:"));
        assert!(prompts[2].contains("TARGETED FAILURE ANCHORS (FIX THESE DIRECTLY):"));
        assert!(prompts[2].contains("TypeError"));
        assert!(prompts[2].contains("summary"));
        // Repair Attempt 2 follows duplicate Attempt 1 -> surfaces DUPLICATE REJECTED + Attempt 1 history.
        assert!(prompts[3].contains("DUPLICATE REJECTED"));
        assert!(prompts[3].contains("Attempt 1 [DUPLICATE"));
        assert!(prompts[3].contains(&build_hash));
        // Repair Attempt 3 follows same-error Attempt 2 -> surfaces SAME ERROR REPEATED,
        // both failed hashes, exact prior TypeError, and callable-method preservation rule.
        assert!(prompts[4].contains("SAME ERROR REPEATED"));
        assert!(prompts[4].contains(&build_hash));
        assert!(prompts[4].contains(&repair2_hash));
        assert!(prompts[4].contains("Attempt 2 [CHECKER"));
        assert!(prompts[4].contains("not callable"));
        assert!(prompts[4].contains("non-callable descriptors, properties"));

        let persisted = load_workspace_state(&project_dir).unwrap();
        assert!(persisted.failed_hashes.contains(&build_hash));
        assert!(persisted.failed_hashes.contains(&repair2_hash));
        assert_eq!(persisted.milestone("m1").unwrap().repair_diagnostics.len(), 3);

        // Case B: Retries exhausted on repeated duplicate patches -> clean rollback preserves
        // accurate `failed_hashes`, `repair_diagnostics`, `last_failed_phase`, and `last_error`.
        let (base2, project_dir2, lang2, shadow2, engine2) = setup_python_test_workspace(
            "repair-stagnation-rollback",
            vec!["python3 tests/test_svc.py".to_owned()],
        );
        std::fs::write(
            project_dir2.join("tests/test_svc.py"),
            concat!(
                "import sys\n",
                "sys.path.insert(0, 'src')\n",
                "from svc import Service\n",
                "assert Service(7).summary() == {'value': 7}\n",
            ),
        )
        .unwrap();
        shadow2.snapshot("seed svc test 2").unwrap();

        let llm_stuck = ScriptedLlm::new(vec![
            r#"{
                "milestones": [{
                    "id": "m1",
                    "title": "Implement Service.summary",
                    "description": "Implement callable Service.summary() in src/svc.py",
                    "target_files": ["src/svc.py"],
                    "expected_symbols": ["Service", "Service.summary"],
                    "shard_index_ids": []
                }]
            }"#,
            build_bad,
            build_bad,
            build_bad,
        ]);

        let cfg2 = ExecutionConfig {
            repair: RepairConfig {
                max_retries: 2,
                ..RepairConfig::default()
            },
            ..ExecutionConfig::default()
        };
        let report2 = ExecutionRunner::new(cfg2)
            .run(&project_dir2, &lang2, &engine2, &llm_stuck, None)
            .await
            .unwrap();

        assert!(!report2.all_passed);
        assert!(shadow2.is_clean().unwrap());

        let persisted2 = load_workspace_state(&project_dir2).unwrap();
        assert_eq!(persisted2.current_milestone, None);
        assert_eq!(persisted2.last_failed_phase.as_deref(), Some("repair"));
        assert!(persisted2.failed_hashes.contains(&build_hash));
        let last_err2 = persisted2.last_error.as_deref().unwrap_or_default();
        assert!(last_err2.contains("Duplicate patch hash"));
        assert!(last_err2.contains("last verifier failure:"));
        let m1_2 = persisted2.milestone("m1").unwrap();
        assert_eq!(m1_2.status, MilestoneStatus::RolledBack);
        assert_eq!(m1_2.last_failed_phase.as_deref(), Some("repair"));
        assert_eq!(m1_2.repair_diagnostics.len(), 2);
        assert!(m1_2.repair_diagnostics.iter().all(|d| d.skipped_duplicate));

        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&base2);
    }

    #[test]
    fn repair_temperature_nudges_from_zero_while_preserving_other_phases_and_nonzero_temps() {
        use crate::sisu_specs::SisuHome;

        let base = std::env::temp_dir().join(format!("sisu-repair-temp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let home = SisuHome::from_dir(base.join("home")).unwrap();

        // 1. Base temperature == 0.0 -> ONLY `ExecutionPhase::Repair` gets nudged to 0.25.
        let greedy_model = ModelConfig {
            source: ModelSource::Local {
                provider: LocalProvider::Ollama,
                base_url: Some("http://localhost:11434".to_owned()),
            },
            model_name: "qwen2.5-coder:7b".to_owned(),
            temperature: Some(0.0),
            max_tokens: None,
            num_ctx: None,
        };
        let greedy_client =
            RigLlmClient::from_model_config(&greedy_model, "sys", &home).unwrap();
        assert_eq!(
            greedy_client.effective_temperature(&LlmRequestOptions::for_phase(ExecutionPhase::Plan)),
            Some(0.0)
        );
        assert_eq!(
            greedy_client
                .effective_temperature(&LlmRequestOptions::for_phase(ExecutionPhase::Build)),
            Some(0.0)
        );
        assert_eq!(
            greedy_client
                .effective_temperature(&LlmRequestOptions::for_phase(ExecutionPhase::Judge)),
            Some(0.0)
        );
        assert_eq!(
            greedy_client.effective_temperature(&LlmRequestOptions::for_phase(
                ExecutionPhase::JudgeRevision
            )),
            Some(0.0)
        );
        assert_eq!(
            greedy_client
                .effective_temperature(&LlmRequestOptions::for_phase(ExecutionPhase::Repair)),
            Some(DEFAULT_REPAIR_ZERO_TEMP_NUDGE)
        );
        assert_eq!(DEFAULT_REPAIR_ZERO_TEMP_NUDGE, 0.25);

        // Explicit per-call override takes precedence over the default nudge.
        let mut custom_opts = LlmRequestOptions::for_phase(ExecutionPhase::Repair);
        custom_opts.temperature_override = Some(0.15);
        assert_eq!(greedy_client.effective_temperature(&custom_opts), Some(0.15));

        // 2. Explicit non-zero base temperature (e.g. 0.4) is preserved unchanged in Repair too.
        let warm_model = ModelConfig {
            temperature: Some(0.4),
            ..greedy_model.clone()
        };
        let warm_client = RigLlmClient::from_model_config(&warm_model, "sys", &home).unwrap();
        assert_eq!(
            warm_client.effective_temperature(&LlmRequestOptions::for_phase(ExecutionPhase::Plan)),
            Some(0.4)
        );
        assert_eq!(
            warm_client
                .effective_temperature(&LlmRequestOptions::for_phase(ExecutionPhase::Build)),
            Some(0.4)
        );
        assert_eq!(
            warm_client
                .effective_temperature(&LlmRequestOptions::for_phase(ExecutionPhase::Repair)),
            Some(0.4)
        );

        // 3. Unset temperature (`None`) stays `None` (uses provider default).
        let unset_model = ModelConfig {
            temperature: None,
            ..greedy_model
        };
        let unset_client = RigLlmClient::from_model_config(&unset_model, "sys", &home).unwrap();
        assert_eq!(
            unset_client
                .effective_temperature(&LlmRequestOptions::for_phase(ExecutionPhase::Repair)),
            None
        );

        // 4. Groq & remote OpenAiCompat API clients emit `json_object` on Plan/Judge,
        //    `None` on Build/Repair, `ollama_num_ctx == None`, and honor repair temp nudge.
        let groq_model = ModelConfig {
            source: ModelSource::Api {
                provider: ApiProvider::Groq,
                api_key: Some("gsk-test-0000".to_owned()),
                base_url: None,
            },
            model_name: "llama-3.3-70b-versatile".to_owned(),
            temperature: Some(0.0),
            max_tokens: None,
            num_ctx: None,
        };
        let groq_client = RigLlmClient::from_model_config(&groq_model, "sys", &home).unwrap();
        assert_eq!(groq_client.ollama_num_ctx(), None);
        assert_eq!(
            groq_client.structured_output_param(&LlmRequestOptions::for_phase(ExecutionPhase::Plan)),
            Some((
                "response_format",
                serde_json::json!({ "type": "json_object" })
            ))
        );
        assert!(
            groq_client
                .structured_output_param(&LlmRequestOptions::for_phase(ExecutionPhase::Build))
                .is_none()
        );
        assert_eq!(
            groq_client.effective_temperature(&LlmRequestOptions::for_phase(ExecutionPhase::Repair)),
            Some(DEFAULT_REPAIR_ZERO_TEMP_NUDGE)
        );

        let remote_compat = ModelConfig {
            source: ModelSource::Api {
                provider: ApiProvider::OpenAiCompat,
                api_key: Some("sk-compat-0000".to_owned()),
                base_url: Some("https://api.example.test/v1".to_owned()),
            },
            model_name: "qwen/qwen3-32b".to_owned(),
            temperature: Some(0.0),
            max_tokens: None,
            num_ctx: None,
        };
        let remote_client =
            RigLlmClient::from_model_config(&remote_compat, "sys", &home).unwrap();
        assert_eq!(
            remote_client
                .structured_output_param(&LlmRequestOptions::for_phase(ExecutionPhase::Judge)),
            Some((
                "response_format",
                serde_json::json!({ "type": "json_object" })
            ))
        );
        assert!(
            remote_client
                .structured_output_param(&LlmRequestOptions::for_phase(ExecutionPhase::Repair))
                .is_none()
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
