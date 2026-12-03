//! Cleanly decoupled, token-budgeted XML `RepairPacket` builder.
//!
//! Designed with zero coupling to `SisuEngine` or `LlmRuntime` so external callers
//! (such as `sisu-mcp`) can assemble deterministic, budget-bounded XML repair packets directly.

use serde::{Deserialize, Serialize};

use crate::knowledge::{ExtractedKnowledge, SymbolKnowledge};
use crate::runner::Diagnostic;
use crate::state::{ActiveMilestone, AttemptLog};

/// Conservative deterministic token estimator (`ceil(chars / 4)`).
pub fn estimate_tokens(text: &str) -> usize {
    let chars = text.chars().count();
    if chars == 0 { 0 } else { chars.div_ceil(4) }
}

/// Token budget configuration for `PacketBuilder`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PacketBudget {
    /// Strict maximum estimated tokens for the entire assembled XML packet.
    pub max_tokens: usize,
    /// Soft ceiling on how many previous failed attempts to consider before trimming.
    pub max_previous_attempts: usize,
}

impl Default for PacketBudget {
    fn default() -> Self {
        Self {
            max_tokens: 3200,
            max_previous_attempts: 4,
        }
    }
}

impl PacketBudget {
    pub fn with_max_tokens(max_tokens: usize) -> Self {
        Self {
            max_tokens: max_tokens.max(64),
            ..Self::default()
        }
    }
}

/// Decoupled input model for a previous failed attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptSummary {
    pub attempt: usize,
    pub error_code: Option<String>,
    pub error_message: String,
    pub patch_summary: Option<String>,
    pub outcome: String,
}

impl From<&AttemptLog> for AttemptSummary {
    fn from(log: &AttemptLog) -> Self {
        Self {
            attempt: log.attempt,
            error_code: log.error_code.clone(),
            error_message: log.error_message.clone(),
            patch_summary: log.patch_summary.clone(),
            outcome: format!("{:?}", log.outcome),
        }
    }
}

/// Decoupled input model for a sniffed API signature / doc snippet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeEntry {
    pub symbol: String,
    pub source_origin: String,
    pub signature: String,
    pub doc_snippet: Option<String>,
}

impl From<&SymbolKnowledge> for KnowledgeEntry {
    fn from(sym: &SymbolKnowledge) -> Self {
        Self {
            symbol: sym.symbol.clone(),
            source_origin: sym.source_origin.clone(),
            signature: sym.signature.clone(),
            doc_snippet: sym.doc_snippet.clone(),
        }
    }
}

/// Pure data input consumed by `PacketBuilder::build` (safe to construct directly from `sisu-mcp`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PackerInput {
    /// Concise text of the single `[>]` active milestone (if present).
    pub milestone_headline: Option<String>,
    /// Optional detail bullets under the active milestone.
    pub milestone_details: Vec<String>,
    /// Failing workspace-relative file path.
    pub file: String,
    /// 1-based failing line number.
    pub error_line: usize,
    /// Optional compiler/exception code (e.g. `E0599`, `TS2339`, `AttributeError`).
    pub error_code: Option<String>,
    /// Concise error headline message.
    pub error_message: String,
    /// Optional raw compiler/traceback excerpt.
    pub error_excerpt: String,
    /// Top-level imports of the failing file.
    pub imports: Vec<String>,
    /// Exact enclosing function/struct/class slice around `error_line`.
    pub broken_slice: String,
    /// 1-based inclusive line bounds of `broken_slice`.
    pub slice_start_line: usize,
    pub slice_end_line: usize,
    /// Sniffed ground-truth signatures and doc snippets.
    pub knowledge: Vec<KnowledgeEntry>,
    /// Recent failed repair attempts (oldest to newest).
    pub previous_attempts: Vec<AttemptSummary>,
}

impl PackerInput {
    /// Convenience constructor wiring outputs from `state`, `runner`, and `knowledge`.
    pub fn from_pipeline(
        milestone: Option<&ActiveMilestone>,
        diagnostic: &Diagnostic,
        extracted: &ExtractedKnowledge,
        recent_attempts: &[AttemptLog],
    ) -> Self {
        let (milestone_headline, milestone_details) = match milestone {
            Some(m) => {
                let head = match &m.id {
                    Some(id) => format!("{id}: {}", m.title),
                    None => m.title.clone(),
                };
                (Some(head), m.details.clone())
            }
            None => (None, Vec::new()),
        };

        Self {
            milestone_headline,
            milestone_details,
            file: extracted.code_context.file.display().to_string(),
            error_line: diagnostic.line,
            error_code: diagnostic.code.clone(),
            error_message: diagnostic.message.clone(),
            error_excerpt: diagnostic.raw_excerpt.clone(),
            imports: extracted.code_context.imports.clone(),
            broken_slice: extracted.code_context.slice_text.clone(),
            slice_start_line: extracted.code_context.start_line,
            slice_end_line: extracted.code_context.end_line,
            knowledge: extracted.symbols.iter().map(KnowledgeEntry::from).collect(),
            previous_attempts: recent_attempts.iter().map(AttemptSummary::from).collect(),
        }
    }
}

/// Token count breakdown per XML section.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SectionTokens {
    /// Direct repair's user goal, when present.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub goal: usize,
    pub milestone: usize,
    pub error: usize,
    pub broken_code: usize,
    pub knowledge: usize,
    pub previous_attempts: usize,
}

/// Final assembled XML repair packet with token accounting and trimming metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepairPacket {
    pub xml: String,
    pub estimated_tokens: usize,
    pub budget_tokens: usize,
    pub section_tokens: SectionTokens,
    pub trimmed_sections: Vec<String>,
}

/// Builds XML-tagged `RepairPacket` payloads under strict token-budget priority trimming.
///
/// Priority order (highest preserved -> lowest trimmed/dropped first):
/// 1. `<error>`
/// 2. `<broken_code>` (broken slice kept intact ahead of imports)
/// 3. `<milestone>` (headline kept ahead of sub-bullets)
/// 4. `<knowledge>` (signatures kept ahead of doc snippets, excess symbols dropped first)
/// 5. `<previous_attempts>` (most recent attempts kept ahead of older attempts)
///
/// Direct repair replaces the milestone section with an optional user goal. Long goals are
/// shortened before truncating the AST slice.
#[derive(Debug, Clone)]
pub struct PacketBuilder {
    budget: PacketBudget,
}

impl Default for PacketBuilder {
    fn default() -> Self {
        Self::new(PacketBudget::default())
    }
}

impl PacketBuilder {
    pub fn new(budget: PacketBudget) -> Self {
        Self { budget }
    }

    /// Assembles the XML-tagged `RepairPacket`, trimming lowest-priority sections first
    /// until `estimated_tokens <= budget.max_tokens`.
    pub fn build(&self, input: &PackerInput) -> RepairPacket {
        self.build_for_repair(input, None, None)
    }

    pub(crate) fn build_for_repair(
        &self,
        input: &PackerInput,
        direct_goal: Option<&str>,
        error_file: Option<&str>,
    ) -> RepairPacket {
        let mut trimmed_sections: Vec<String> = Vec::new();
        let direct = direct_goal.is_some();
        let mut goal = direct_goal
            .filter(|goal| !goal.trim().is_empty())
            .map(str::to_owned);
        let mut goal_truncated = false;

        // Working copies of each section that we progressively trim from lowest priority up.
        let mut attempts: Vec<AttemptSummary> = input
            .previous_attempts
            .iter()
            .rev()
            .take(self.budget.max_previous_attempts)
            .cloned()
            .collect();
        attempts.reverse();

        let mut knowledge_entries: Vec<KnowledgeEntry> = input.knowledge.clone();
        let mut include_knowledge_docs = true;

        let mut milestone_details = input.milestone_details.clone();
        let mut include_milestone = input.milestone_headline.is_some();

        let mut imports = input.imports.clone();
        let mut broken_slice = input.broken_slice.clone();

        let mut error_excerpt = input.error_excerpt.clone();
        let mut error_message = input.error_message.clone();

        // Render after each trimming step so the estimate includes all section delimiters.
        let render = |include_ms: bool,
                      ms_details: &[String],
                      err_msg: &str,
                      err_ex: &str,
                      imps: &[String],
                      slice: &str,
                      know: &[KnowledgeEntry],
                      with_docs: bool,
                      atts: &[AttemptSummary],
                      goal: Option<&str>,
                      goal_truncated: bool| {
            let milestone_body = if include_ms {
                let mut body = input.milestone_headline.clone().unwrap_or_default();
                for d in ms_details {
                    body.push_str("\n- ");
                    body.push_str(d);
                }
                sanitize_closing_tag(&body, "milestone")
            } else {
                String::new()
            };

            let mut error_body = format!(
                "file: {}:{}\n",
                error_file.unwrap_or(&input.file),
                input.error_line
            );
            if let Some(code) = &input.error_code {
                error_body.push_str(&format!("code: {code}\n"));
            }
            error_body.push_str(&format!("message: {err_msg}"));
            if !err_ex.trim().is_empty() && err_ex.trim() != err_msg.trim() {
                error_body.push_str("\nexcerpt:\n");
                error_body.push_str(err_ex.trim());
            }
            let error_body = sanitize_closing_tag(&error_body, "error");

            let mut code_body = String::new();
            if !imps.is_empty() {
                code_body.push_str("// imports\n");
                code_body.push_str(&imps.join("\n"));
                code_body.push_str("\n\n");
            }
            code_body.push_str(slice);
            let code_body = sanitize_closing_tag(&code_body, "broken_code");

            let knowledge_body = if know.is_empty() {
                String::new()
            } else {
                let blocks: Vec<String> = know
                    .iter()
                    .map(|k| {
                        let mut s = format!("[{}] {}\n{}", k.source_origin, k.symbol, k.signature);
                        if with_docs
                            && let Some(doc) = &k.doc_snippet
                            && !doc.trim().is_empty()
                        {
                            s.push_str(&format!("\n// doc: {}", doc.trim()));
                        }
                        s
                    })
                    .collect();
                sanitize_closing_tag(&blocks.join("\n---\n"), "knowledge")
            };

            let attempts_body = if atts.is_empty() {
                String::new()
            } else {
                let lines: Vec<String> = atts
                    .iter()
                    .map(|a| {
                        let code_tag = a.error_code.as_deref().unwrap_or("ERR");
                        let summary = escape_xml_text(
                            a.patch_summary.as_deref().unwrap_or("no patch applied"),
                        );
                        format!(
                            "attempt {}: [{}] {} | tried: {} | outcome: {}",
                            a.attempt, code_tag, a.error_message, summary, a.outcome
                        )
                    })
                    .collect();
                sanitize_closing_tag(&lines.join("\n"), "previous_attempts")
            };

            let scope_xml = if direct {
                goal.map_or_else(String::new, |goal| {
                    let body = escape_xml_text(goal);
                    let omitted = if goal_truncated { "\n…" } else { "" };
                    format!("<goal>\n{body}{omitted}\n</goal>\n")
                })
            } else {
                format!("<milestone>\n{milestone_body}\n</milestone>\n")
            };
            let error_xml = format!("<error>\n{error_body}\n</error>");
            let broken_xml = format!(
                "<broken_code file=\"{}\" lines=\"{}-{}\">\n{code_body}\n</broken_code>",
                escape_xml_attr(&input.file),
                input.slice_start_line,
                input.slice_end_line,
            );
            let knowledge_xml = format!("<knowledge>\n{knowledge_body}\n</knowledge>");
            let attempts_xml =
                format!("<previous_attempts>\n{attempts_body}\n</previous_attempts>");

            let section_tokens = SectionTokens {
                goal: if direct {
                    estimate_tokens(scope_xml.trim_end())
                } else {
                    0
                },
                milestone: if direct {
                    0
                } else {
                    estimate_tokens(scope_xml.trim_end())
                },
                error: estimate_tokens(&error_xml),
                broken_code: estimate_tokens(&broken_xml),
                knowledge: estimate_tokens(&knowledge_xml),
                previous_attempts: estimate_tokens(&attempts_xml),
            };

            let xml =
                format!("{scope_xml}{error_xml}\n{broken_xml}\n{knowledge_xml}\n{attempts_xml}");
            (xml, section_tokens)
        };

        let mut mark_trimmed = |section: &str| {
            if !trimmed_sections.iter().any(|s| s == section) {
                trimmed_sections.push(section.to_string());
            }
        };

        loop {
            let (xml, section_tokens) = render(
                include_milestone,
                &milestone_details,
                &error_message,
                &error_excerpt,
                &imports,
                &broken_slice,
                &knowledge_entries,
                include_knowledge_docs,
                &attempts,
                goal.as_deref(),
                goal_truncated,
            );
            let total_tokens = estimate_tokens(&xml);
            if total_tokens <= self.budget.max_tokens {
                return RepairPacket {
                    xml,
                    estimated_tokens: total_tokens,
                    budget_tokens: self.budget.max_tokens,
                    section_tokens,
                    trimmed_sections,
                };
            }

            // Priority 5 (trim first): drop oldest previous attempts one by one.
            if !attempts.is_empty() {
                attempts.remove(0);
                mark_trimmed("previous_attempts");
                continue;
            }

            // Priority 4a: strip doc snippets from knowledge entries before dropping signatures.
            if include_knowledge_docs && knowledge_entries.iter().any(|k| k.doc_snippet.is_some()) {
                include_knowledge_docs = false;
                mark_trimmed("knowledge");
                continue;
            }

            // Priority 4b: drop lowest-ranked knowledge entries from the back.
            if !knowledge_entries.is_empty() {
                knowledge_entries.pop();
                mark_trimmed("knowledge");
                continue;
            }

            // Priority 3: trim milestone detail bullets, then milestone headline.
            if !milestone_details.is_empty() {
                milestone_details.pop();
                mark_trimmed("milestone");
                continue;
            }
            if include_milestone {
                include_milestone = false;
                mark_trimmed("milestone");
                continue;
            }

            // Priority 2a: drop file imports before truncating the broken slice itself.
            if !imports.is_empty() {
                imports.pop();
                mark_trimmed("broken_code");
                continue;
            }

            // Priority 1a: shrink verbose error excerpt before cutting the broken code slice.
            if !error_excerpt.is_empty() {
                if error_excerpt.len() > 160 {
                    error_excerpt =
                        truncate_chars(&error_excerpt, error_excerpt.chars().count() / 2);
                } else {
                    error_excerpt.clear();
                }
                mark_trimmed("error");
                continue;
            }

            // Preserve a concise goal ahead of truncating the AST slice.
            if let Some(goal) = &mut goal {
                let length = goal.chars().count();
                if length > 64 {
                    *goal = truncate_chars(goal, ((length * 3) / 4).max(64));
                    goal_truncated = true;
                    mark_trimmed("goal");
                    continue;
                }
            }

            // Priority 2b: truncate broken code slice only under extreme budget pressure.
            if broken_slice.chars().count() > 64 {
                let target = (broken_slice.chars().count() * 3) / 4;
                broken_slice = truncate_chars(&broken_slice, target.max(64));
                mark_trimmed("broken_code");
                continue;
            }

            // Priority 1b: last resort truncate error_message so we converge cleanly.
            if error_message.chars().count() > 48 {
                let target = (error_message.chars().count() * 3) / 4;
                error_message = truncate_chars(&error_message, target.max(48));
                mark_trimmed("error");
                continue;
            }

            // Cannot trim further without removing XML envelope tags.
            return RepairPacket {
                xml,
                estimated_tokens: total_tokens,
                budget_tokens: self.budget.max_tokens,
                section_tokens,
                trimmed_sections,
            };
        }
    }
}

fn is_zero(number: &usize) -> bool {
    *number == 0
}

fn escape_xml_text(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn escape_xml_attr(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn sanitize_closing_tag(body: &str, tag: &str) -> String {
    let needle = format!("</{tag}>");
    if body.contains(&needle) {
        body.replace(&needle, &format!("<\\/{tag}>"))
    } else {
        body.to_string()
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let truncated: String = text.chars().take(max_chars).collect();
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_input() -> PackerInput {
        PackerInput {
            milestone_headline: Some("M2: Fix HttpClient call signature".into()),
            milestone_details: vec![
                "Update src/lib.rs to call HttpClient::get_json".into(),
                "Pass timeout_ms explicitly".into(),
            ],
            file: "src/lib.rs".into(),
            error_line: 14,
            error_code: Some("E0599".into()),
            error_message: "no method named `fetch_json` found for struct `HttpClient`".into(),
            error_excerpt: "error[E0599]: no method named `fetch_json` found for struct `HttpClient`\n --> src/lib.rs:14:12".into(),
            imports: vec!["use acme_http::HttpClient;".into()],
            broken_slice: "pub fn load(client: &HttpClient) -> Result<String, &'static str> {\n    client.fetch_json(\"https://example.com\")\n}".into(),
            slice_start_line: 12,
            slice_end_line: 15,
            knowledge: vec![
                KnowledgeEntry {
                    symbol: "HttpClient::get_json".into(),
                    source_origin: "cargo:acme_http-0.4.2".into(),
                    signature: "pub fn get_json(&self, url: &str, timeout_ms: u64) -> Result<String, &'static str>".into(),
                    doc_snippet: Some("Fetches JSON with an explicit timeout in milliseconds.".into()),
                },
                KnowledgeEntry {
                    symbol: "HttpClient::post_json".into(),
                    source_origin: "cargo:acme_http-0.4.2".into(),
                    signature: "pub fn post_json(&self, url: &str, body: &str) -> Result<String, &'static str>".into(),
                    doc_snippet: Some("Posts JSON payload.".into()),
                },
            ],
            previous_attempts: vec![
                AttemptSummary {
                    attempt: 1,
                    error_code: Some("E0599".into()),
                    error_message: "no method named `fetch`".into(),
                    patch_summary: Some("tried client.fetch()".into()),
                    outcome: "VerificationFailed".into(),
                },
                AttemptSummary {
                    attempt: 2,
                    error_code: Some("E0599".into()),
                    error_message: "no method named `fetch_json`".into(),
                    patch_summary: Some("tried client.fetch_json()".into()),
                    outcome: "VerificationFailed".into(),
                },
            ],
        }
    }

    #[test]
    fn builds_full_xml_packet_with_all_five_tags() {
        let packet = PacketBuilder::default().build(&sample_input());
        assert!(packet.xml.contains("<milestone>"));
        assert!(packet.xml.contains("<error>"));
        assert!(
            packet
                .xml
                .contains("<broken_code file=\"src/lib.rs\" lines=\"12-15\">")
        );
        assert!(packet.xml.contains("<knowledge>"));
        assert!(packet.xml.contains("<previous_attempts>"));
        assert!(packet.xml.contains("HttpClient::get_json"));
        assert!(packet.trimmed_sections.is_empty());
        assert!(packet.estimated_tokens <= packet.budget_tokens);
    }

    #[test]
    fn priority_trims_previous_attempts_and_knowledge_before_error_and_code() {
        let tight = PacketBuilder::new(PacketBudget::with_max_tokens(180)).build(&sample_input());
        assert!(
            tight.estimated_tokens <= 180,
            "expected <= 180 tokens, got {}",
            tight.estimated_tokens
        );
        // Lowest priority sections trimmed first, while critical error and broken code remain intact!
        assert!(
            tight
                .trimmed_sections
                .contains(&"previous_attempts".to_string())
        );
        assert!(tight.xml.contains("client.fetch_json"));
        assert!(tight.xml.contains("E0599"));
    }

    #[test]
    fn direct_repair_trims_long_goals_without_dropping_the_diagnostic_or_slice() {
        let input = sample_input();
        let builder = PacketBuilder::new(PacketBudget::with_max_tokens(210));
        let goal = format!(
            "Fix <call> & preserve its behavior. {}",
            "more text ".repeat(200)
        );
        let packet = builder.build_for_repair(&input, Some(&goal), None);
        assert!(packet.estimated_tokens <= packet.budget_tokens);
        assert!(
            packet
                .trimmed_sections
                .iter()
                .any(|section| section == "goal")
        );
        assert!(
            packet
                .xml
                .contains("Fix &lt;call&gt; &amp; preserve its behavior.")
        );
        assert!(packet.xml.contains(&input.broken_slice));
        assert!(packet.xml.contains("E0599"));
        assert!(!packet.xml.contains("<milestone>"));
        assert!(packet.section_tokens.goal > 0);

        let bare = builder.build_for_repair(&input, Some(" \n "), None);
        assert!(!bare.xml.contains("<goal>"));
        assert!(!bare.xml.contains("<milestone>"));
    }
}
