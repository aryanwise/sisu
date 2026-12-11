use std::collections::HashSet;

use crate::sisu_search::db::SearchPhase;
use crate::sisu_search::schema::{RecordKind, SnippetRecord};
use crate::sisu_search::tokenizer::tokenize_code_terms;

/// Candidate retrieved from Tantivy BM25 before reranking.
#[derive(Debug, Clone)]
pub struct SearchCandidate {
    pub record: SnippetRecord,
    pub bm25_score: f32,
}

/// Reranked candidate with both raw BM25 and final combined score.
#[derive(Debug, Clone)]
pub struct RankedCandidate {
    pub record: SnippetRecord,
    pub bm25_score: f32,
    pub final_score: f32,
}

/// Pluggable reranker trait so lightweight lexical rerankers today can be
/// swapped cleanly for trained classification rerankers (e.g. Laya/Jev) later.
pub trait Reranker: Send + Sync {
    fn name(&self) -> &'static str;

    fn rerank(
        &self,
        phase: SearchPhase,
        query: &str,
        candidates: Vec<SearchCandidate>,
        top_k: usize,
    ) -> Vec<RankedCandidate>;
}

/// Tunable weights for [`LexicalSymbolReranker`].
#[derive(Debug, Clone, Copy)]
pub struct LexicalRerankerWeights {
    pub exact_symbol_plan_bonus: f32,
    pub exact_symbol_repair_bonus: f32,
    pub symbol_subtoken_bonus: f32,
    pub plan_metadata_overlap_bonus: f32,
    pub plan_primary_kind_bonus: f32,
    pub repair_exact_error_tag_bonus: f32,
    pub repair_subtoken_error_tag_bonus: f32,
    pub repair_gotcha_bonus: f32,
}

impl Default for LexicalRerankerWeights {
    fn default() -> Self {
        Self {
            exact_symbol_plan_bonus: 3.0,
            exact_symbol_repair_bonus: 2.5,
            symbol_subtoken_bonus: 1.5,
            plan_metadata_overlap_bonus: 2.0,
            plan_primary_kind_bonus: 0.5,
            repair_exact_error_tag_bonus: 3.5,
            repair_subtoken_error_tag_bonus: 1.5,
            repair_gotcha_bonus: 2.0,
        }
    }
}

/// Deterministic lexical + symbol + phase-aware reranker.
///
/// Works identically across all languages and frameworks using `code_tok`
/// identifier splitting (`snake_case` and `camelCase`).
#[derive(Debug, Clone, Default)]
pub struct LexicalSymbolReranker {
    pub weights: LexicalRerankerWeights,
}

impl LexicalSymbolReranker {
    pub fn with_weights(weights: LexicalRerankerWeights) -> Self {
        Self { weights }
    }
}

impl Reranker for LexicalSymbolReranker {
    fn name(&self) -> &'static str {
        "lexical_symbol_reranker"
    }

    fn rerank(
        &self,
        phase: SearchPhase,
        query: &str,
        candidates: Vec<SearchCandidate>,
        top_k: usize,
    ) -> Vec<RankedCandidate> {
        if candidates.is_empty() || top_k == 0 {
            return Vec::new();
        }

        let query_lower = query.to_ascii_lowercase();
        let query_tokens: HashSet<String> = tokenize_code_terms(query).into_iter().collect();

        let mut ranked: Vec<RankedCandidate> = candidates
            .into_iter()
            .map(|cand| {
                let bonus = self.compute_bonus(phase, &query_lower, &query_tokens, &cand.record);
                RankedCandidate {
                    bm25_score: cand.bm25_score,
                    final_score: cand.bm25_score + bonus,
                    record: cand.record,
                }
            })
            .collect();

        ranked.sort_by(|a, b| {
            b.final_score
                .total_cmp(&a.final_score)
                .then_with(|| b.bm25_score.total_cmp(&a.bm25_score))
                .then_with(|| a.record.index_id.cmp(&b.record.index_id))
        });

        ranked.truncate(top_k);
        ranked
    }
}

impl LexicalSymbolReranker {
    fn compute_bonus(
        &self,
        phase: SearchPhase,
        query_lower: &str,
        query_tokens: &HashSet<String>,
        record: &SnippetRecord,
    ) -> f32 {
        let mut bonus = 0.0f32;
        let symbol_lower = record.symbol.to_ascii_lowercase();
        let symbol_tokens: HashSet<String> = tokenize_code_terms(&record.symbol).into_iter().collect();

        let symbol_is_compound = symbol_lower
            .chars()
            .any(|c| !(c.is_ascii_alphanumeric() || c == '_'));
        let exact_symbol_hit = !symbol_lower.is_empty()
            && (query_tokens.contains(&symbol_lower)
                || (symbol_is_compound && query_lower.contains(&symbol_lower)));
        if exact_symbol_hit {
            bonus += match phase {
                SearchPhase::Repair => self.weights.exact_symbol_repair_bonus,
                SearchPhase::Plan | SearchPhase::Build => self.weights.exact_symbol_plan_bonus,
            };
        } else if !symbol_tokens.is_empty() {
            let overlap = symbol_tokens
                .iter()
                .filter(|t| query_tokens.contains(*t))
                .count();
            if overlap > 0 {
                bonus += self.weights.symbol_subtoken_bonus
                    * (overlap as f32 / symbol_tokens.len() as f32);
            }
        }

        match phase {
            SearchPhase::Plan | SearchPhase::Build => {
                // Boost overlap with lightweight Plan metadata (description, helper, topic).
                let mut meta_tokens: HashSet<String> = HashSet::new();
                for text in [&record.description, &record.helper, &record.topic] {
                    meta_tokens.extend(tokenize_code_terms(text));
                }
                if !query_tokens.is_empty() && !meta_tokens.is_empty() {
                    let hits = query_tokens
                        .iter()
                        .filter(|t| meta_tokens.contains(*t))
                        .count();
                    bonus += self.weights.plan_metadata_overlap_bonus
                        * (hits as f32 / query_tokens.len() as f32);
                }
                if matches!(record.kind, RecordKind::Symbol | RecordKind::Recipe) {
                    bonus += self.weights.plan_primary_kind_bonus;
                }
            }
            SearchPhase::Repair => {
                // Strong boost on matching error_tags + explicit bonus for gotcha entries.
                // Count distinct exact error_tag matches so records matching BOTH an
                // exception class and a specific diagnostic code/phrase outrank records
                // matching only a generic exception name.
                let mut specific_tag_matches = 0usize;
                let mut generic_tag_matches = 0usize;
                let mut seen_exact: HashSet<String> = HashSet::new();
                let mut subtoken_tag_score = 0.0f32;

                for tag in &record.error_tags {
                    let tag_lower = tag.to_ascii_lowercase();
                    if tag_lower.is_empty() {
                        continue;
                    }
                    let tag_is_phrase_or_slug = tag_lower
                        .chars()
                        .any(|c| !(c.is_ascii_alphanumeric() || c == '_'));
                    let exact_matched = query_tokens.contains(&tag_lower)
                        || (tag_is_phrase_or_slug && query_lower.contains(&tag_lower));
                    if exact_matched {
                        if seen_exact.insert(tag_lower.clone()) {
                            if is_generic_stdlib_exception(&tag_lower) {
                                generic_tag_matches += 1;
                            } else {
                                specific_tag_matches += 1;
                            }
                        }
                        continue;
                    }
                    let tag_tokens: HashSet<String> = tokenize_code_terms(tag).into_iter().collect();
                    if !tag_tokens.is_empty() {
                        let overlap = tag_tokens
                            .iter()
                            .filter(|t| query_tokens.contains(*t))
                            .count();
                        if overlap > 0 {
                            let ratio = overlap as f32 / tag_tokens.len() as f32;
                            if ratio > subtoken_tag_score {
                                subtoken_tag_score = ratio;
                            }
                        }
                    }
                }

                if specific_tag_matches > 0 {
                    let extra = (specific_tag_matches.saturating_sub(1)).min(3) as f32;
                    bonus += self.weights.repair_exact_error_tag_bonus
                        + extra * (self.weights.repair_exact_error_tag_bonus * 0.5);
                    if generic_tag_matches > 0 {
                        bonus += self.weights.repair_exact_error_tag_bonus * 0.25;
                    }
                } else if generic_tag_matches > 0 {
                    // Generic stdlib exception names (e.g. ImportError, ValueError) receive a
                    // reduced weight when neither the record's symbol nor any specific tag matched,
                    // avoiding false promotions of unrelated entries.
                    let scale = if exact_symbol_hit { 0.85 } else { 0.35 };
                    bonus += self.weights.repair_exact_error_tag_bonus * scale;
                } else if subtoken_tag_score > 0.0 {
                    bonus += self.weights.repair_subtoken_error_tag_bonus * subtoken_tag_score;
                }

                if record.kind == RecordKind::Gotcha {
                    bonus += self.weights.repair_gotcha_bonus;
                }
            }
        }

        bonus
    }
}

fn is_generic_stdlib_exception(lower_tag: &str) -> bool {
    matches!(
        lower_tag,
        "importerror"
            | "valueerror"
            | "typeerror"
            | "keyerror"
            | "runtimeerror"
            | "assertionerror"
            | "exception"
            | "error"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_candidate(
        id: &str,
        kind: RecordKind,
        symbol: &str,
        desc: &str,
        error_tags: Vec<&str>,
        bm25_score: f32,
    ) -> SearchCandidate {
        SearchCandidate {
            record: SnippetRecord {
                index_id: id.to_owned(),
                pack_id: "python_pydantic_2_14".to_owned(),
                language: "python".to_owned(),
                framework: "pydantic".to_owned(),
                version: "2.14".to_owned(),
                exact_version_seen: None,
                kind,
                topic: "validators".to_owned(),
                symbol: symbol.to_owned(),
                description: desc.to_owned(),
                helper: "Usage guidance".to_owned(),
                code: String::new(),
                error_tags: error_tags.into_iter().map(str::to_owned).collect(),
                related_ids: Vec::new(),
                updated_at: None,
            },
            bm25_score,
        }
    }

    #[test]
    fn boosts_gotcha_and_error_tags_in_repair_phase() {
        let reranker = LexicalSymbolReranker::default();
        let candidates = vec![
            make_candidate(
                "rec:recipe",
                RecordKind::Recipe,
                "model_dump",
                "Serialize model to dict.",
                vec![],
                4.0,
            ),
            make_candidate(
                "rec:gotcha",
                RecordKind::Gotcha,
                "model_dump",
                "v1 .dict() was replaced by .model_dump().",
                vec!["AttributeError", "dict_deprecated"],
                3.2,
            ),
        ];

        let ranked = reranker.rerank(
            SearchPhase::Repair,
            "AttributeError: 'User' object has no attribute 'dict'",
            candidates,
            2,
        );
        assert_eq!(ranked[0].record.index_id, "rec:gotcha");
        assert!(ranked[0].final_score > ranked[1].final_score);
    }

    #[test]
    fn boosts_exact_symbol_match_in_plan_phase() {
        let reranker = LexicalSymbolReranker::default();
        let candidates = vec![
            make_candidate(
                "rec:other",
                RecordKind::Recipe,
                "field_validator",
                "Validates one field.",
                vec![],
                3.5,
            ),
            make_candidate(
                "rec:exact",
                RecordKind::Recipe,
                "model_validator",
                "Validates multiple fields together.",
                vec![],
                3.0,
            ),
        ];

        let ranked = reranker.rerank(
            SearchPhase::Plan,
            "cross field model_validator",
            candidates,
            2,
        );
        assert_eq!(ranked[0].record.index_id, "rec:exact");
    }
}
