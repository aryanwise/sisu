use std::fmt;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

pub use crate::sisu_specs::shards::normalize_shard_id as normalize_pack_id;

/// Category of a knowledge record in a framework/language pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RecordKind {
    Symbol,
    Recipe,
    Gotcha,
}

impl RecordKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Symbol => "symbol",
            Self::Recipe => "recipe",
            Self::Gotcha => "gotcha",
        }
    }
}

impl fmt::Display for RecordKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RecordKind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "symbol" => Ok(Self::Symbol),
            "recipe" => Ok(Self::Recipe),
            "gotcha" => Ok(Self::Gotcha),
            other => bail!("invalid record kind '{other}' (expected symbol|recipe|gotcha)"),
        }
    }
}

/// Generic one-record-per-snippet JSONL schema shared across all languages and
/// frameworks (e.g. `data/packs/<lang>/<framework>_<ver>.jsonl`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnippetRecord {
    /// Exact unique key used for O(1) `build_fetch` and `related_ids` lookups.
    pub index_id: String,
    /// Pack / shard identifier (e.g. `"python_pydantic_2_14"`).
    /// Auto-derived from `language`, `framework`, and `version` if omitted in JSONL.
    #[serde(default)]
    pub pack_id: String,
    /// Normalized lowercase language identifier (e.g. `"python"`, `"typescript"`, `"rust"`).
    pub language: String,
    /// Normalized lowercase framework/library identifier (e.g. `"pydantic"`, `"axum"`, `"threejs"`).
    pub framework: String,
    /// Normalized `major.minor` version (e.g. `"2.14"`, `"0.8"`).
    pub version: String,
    /// Optional exact patch version observed when the snippet was curated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exact_version_seen: Option<String>,
    /// Record category: `symbol`, `recipe`, or `gotcha`.
    pub kind: RecordKind,
    /// High-level topic/category within the framework (e.g. `"validators"`, `"routing"`).
    #[serde(default)]
    pub topic: String,
    /// Primary API symbol, function, class, macro, or decorator name.
    pub symbol: String,
    /// Concise summary returned in Plan mode (also accepts `"one_liner"` or `"desc"` aliases).
    #[serde(alias = "one_liner", alias = "desc")]
    pub description: String,
    /// Usage guidance / when-to-use hint returned in Plan mode.
    #[serde(default)]
    pub helper: String,
    /// Full runnable/idiomatic code snippet returned in Build and Repair modes.
    #[serde(default)]
    pub code: String,
    /// Error types, exception names, compiler codes, and deprecated APIs matched during Repair.
    #[serde(default)]
    pub error_tags: Vec<String>,
    /// Prerequisite/related `index_id`s fetched in 1-hop `build_fetch` (up to 2).
    #[serde(default)]
    pub related_ids: Vec<String>,
    /// Optional last-updated ISO date string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

impl SnippetRecord {
    /// Validate required fields and normalize identifiers (`language`, `framework`,
    /// `version`, and `pack_id`).
    pub fn normalize_and_validate(&mut self) -> Result<()> {
        self.index_id = self.index_id.trim().to_owned();
        self.language = self.language.trim().to_ascii_lowercase();
        self.framework = self.framework.trim().to_ascii_lowercase();
        self.version = normalize_version_string(&self.version);
        self.topic = self.topic.trim().to_owned();
        self.symbol = self.symbol.trim().to_owned();
        self.description = self.description.trim().to_owned();
        self.helper = self.helper.trim().to_owned();
        self.pack_id = self.pack_id.trim().to_owned();

        if self.index_id.is_empty() {
            bail!("snippet record 'index_id' cannot be empty");
        }
        if self.language.is_empty() {
            bail!("snippet record '{}' has empty 'language'", self.index_id);
        }
        if self.framework.is_empty() {
            bail!("snippet record '{}' has empty 'framework'", self.index_id);
        }
        if self.version.is_empty() {
            bail!("snippet record '{}' has empty 'version'", self.index_id);
        }
        if self.symbol.is_empty() {
            bail!("snippet record '{}' has empty 'symbol'", self.index_id);
        }
        if self.description.is_empty() {
            bail!(
                "snippet record '{}' has empty 'description'",
                self.index_id
            );
        }

        let derived_pack_id = canonical_pack_id(&self.language, &self.framework, &self.version);
        let normalized_pack_id = normalize_pack_id(&self.pack_id);
        if normalized_pack_id.is_empty()
            || normalized_pack_id == derived_pack_id
            || is_patch_variant_of(&normalized_pack_id, &derived_pack_id)
        {
            self.pack_id = derived_pack_id;
        } else {
            self.pack_id = normalized_pack_id;
        }

        self.error_tags = self
            .error_tags
            .iter()
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
            .collect();
        self.related_ids = self
            .related_ids
            .iter()
            .map(|r| r.trim().to_owned())
            .filter(|r| !r.is_empty() && r != &self.index_id)
            .collect();

        Ok(())
    }

    /// Convert to lightweight Plan-mode metadata (strictly excludes `code`).
    pub fn to_plan_hit(&self, score: f32) -> PlanHit {
        PlanHit {
            index_id: self.index_id.clone(),
            symbol: self.symbol.clone(),
            desc: self.description.clone(),
            helper: self.helper.clone(),
            kind: self.kind,
            score,
        }
    }

    /// Convert to full Repair-mode hit (includes `code`, `error_tags`, and `related_ids`).
    pub fn to_repair_hit(&self, score: f32) -> RepairHit {
        RepairHit {
            index_id: self.index_id.clone(),
            symbol: self.symbol.clone(),
            kind: self.kind,
            desc: self.description.clone(),
            helper: self.helper.clone(),
            code: self.code.clone(),
            error_tags: self.error_tags.clone(),
            related_ids: self.related_ids.clone(),
            score,
        }
    }
}

/// Metadata for an ingested knowledge pack stored in SQLite (`packs` table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackMetadata {
    pub pack_id: String,
    pub language: String,
    pub framework: String,
    pub version: String,
    pub record_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    pub indexed_at: String,
}

/// Lightweight metadata returned by `plan_lookup` (intentionally omits `code`
/// to avoid context bloat during planning).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanHit {
    pub index_id: String,
    pub symbol: String,
    pub desc: String,
    pub helper: String,
    pub kind: RecordKind,
    pub score: f32,
}

/// Full snippet + up to two 1-hop prerequisite snippets returned by `build_fetch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildSnippet {
    pub primary: SnippetRecord,
    pub prerequisites: Vec<SnippetRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_related_ids: Vec<String>,
}

/// Full diagnostic snippet returned by `repair_lookup`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RepairHit {
    pub index_id: String,
    pub symbol: String,
    pub kind: RecordKind,
    pub desc: String,
    pub helper: String,
    pub code: String,
    pub error_tags: Vec<String>,
    pub related_ids: Vec<String>,
    pub score: f32,
}

/// Optional exact-match filter scoped to one or more canonical packs, language,
/// framework, or version.
///
/// Multi-pack scoping (`pack_ids` or [`SearchFilter::for_packs`]) normalizes,
/// deduplicates, and sorts pack IDs deterministically so workspaces with
/// multiple matched dependencies scope retrieval predictably.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchFilter {
    pub pack_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pack_ids: Vec<String>,
    pub language: Option<String>,
    pub framework: Option<String>,
    pub version: Option<String>,
}

impl SearchFilter {
    pub fn for_pack(pack_id: impl Into<String>) -> Self {
        let normalized = normalize_pack_id(&pack_id.into());
        Self {
            pack_id: (!normalized.is_empty()).then_some(normalized),
            ..Default::default()
        }
    }

    /// Scope retrieval deterministically to one or more pack/shard IDs
    /// (normalized, deduplicated, and sorted).
    pub fn for_packs<I, S>(pack_ids: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut ids: Vec<String> = pack_ids
            .into_iter()
            .map(|id| normalize_pack_id(&id.into()))
            .filter(|id| !id.is_empty())
            .collect();
        ids.sort();
        ids.dedup();
        match ids.len() {
            0 => Self::default(),
            1 => Self {
                pack_id: ids.into_iter().next(),
                ..Default::default()
            },
            _ => Self {
                pack_ids: ids,
                ..Default::default()
            },
        }
    }

    pub fn for_framework(
        language: impl Into<String>,
        framework: impl Into<String>,
        version: Option<String>,
    ) -> Self {
        Self {
            pack_id: None,
            pack_ids: Vec::new(),
            language: Some(language.into().trim().to_ascii_lowercase()),
            framework: Some(framework.into().trim().to_ascii_lowercase()),
            version: version.map(|v| normalize_version_string(&v)),
        }
    }

    /// Return the canonical, deduplicated, sorted list of pack IDs scoped by this filter.
    pub fn effective_pack_ids(&self) -> Vec<String> {
        let mut ids = Vec::new();
        if let Some(pid) = self.pack_id.as_deref() {
            let norm = normalize_pack_id(pid);
            if !norm.is_empty() {
                ids.push(norm);
            }
        }
        for pid in &self.pack_ids {
            let norm = normalize_pack_id(pid);
            if !norm.is_empty() {
                ids.push(norm);
            }
        }
        ids.sort();
        ids.dedup();
        ids
    }
}

/// Build canonical pack ID `<language>_<framework>_<ver_underscored>` (e.g.
/// `"python_pydantic_2_14"`).
pub fn canonical_pack_id(language: &str, framework: &str, version: &str) -> String {
    let lang = normalize_pack_id(language);
    let fw = normalize_pack_id(framework);
    let ver = normalize_pack_id(&normalize_version_string(version));
    format!("{lang}_{fw}_{ver}")
}

fn is_patch_variant_of(candidate: &str, canonical: &str) -> bool {
    let Some(rest) = candidate.strip_prefix(canonical) else {
        return false;
    };
    let Some(suffix) = rest.strip_prefix('_') else {
        return false;
    };
    !suffix.is_empty()
        && suffix
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b'_')
}

/// Normalize `major.minor[.patch...]` versions to `major.minor` (stripping leading `v`).
pub fn normalize_version_string(raw: &str) -> String {
    let stripped = raw
        .trim()
        .strip_prefix('v')
        .or_else(|| raw.trim().strip_prefix('V'))
        .unwrap_or_else(|| raw.trim());
    let parts: Vec<&str> = stripped.split('.').collect();
    if parts.len() >= 2
        && !parts[0].is_empty()
        && !parts[1].is_empty()
        && parts[0].bytes().all(|b| b.is_ascii_digit())
        && parts[1].bytes().all(|b| b.is_ascii_digit())
    {
        format!("{}.{}", parts[0], parts[1])
    } else {
        stripped.to_ascii_lowercase()
    }
}

/// Parse and validate snippet records from a JSONL string (blank lines skipped).
pub fn parse_jsonl_str(raw: &str) -> Result<Vec<SnippetRecord>> {
    let mut records = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut rec: SnippetRecord = serde_json::from_str(trimmed)
            .with_context(|| format!("failed to parse JSONL record on line {}", idx + 1))?;
        rec.normalize_and_validate()
            .with_context(|| format!("invalid JSONL record on line {}", idx + 1))?;
        records.push(rec);
    }
    Ok(records)
}

/// Stream-parse and validate snippet records from a `.jsonl` file on disk.
pub fn load_jsonl_file(path: &Path) -> Result<Vec<SnippetRecord>> {
    let file = File::open(path)
        .with_context(|| format!("failed to open JSONL pack {}", path.display()))?;
    let reader = BufReader::new(file);
    let mut records = Vec::new();

    for (idx, line_res) in reader.lines().enumerate() {
        let line = line_res
            .with_context(|| format!("failed reading {} line {}", path.display(), idx + 1))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut rec: SnippetRecord = serde_json::from_str(trimmed).with_context(|| {
            format!(
                "failed to parse JSONL record in {} on line {}",
                path.display(),
                idx + 1
            )
        })?;
        rec.normalize_and_validate().with_context(|| {
            format!(
                "invalid JSONL record in {} on line {}",
                path.display(),
                idx + 1
            )
        })?;
        records.push(rec);
    }

    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_generic_jsonl_records_and_derives_pack_id() {
        let jsonl = r#"
{"index_id":"pydantic:2.14:model_validator:01","pack_id":"python_pydantic_2_14","language":"Python","framework":"Pydantic","version":"2.14.4","kind":"recipe","topic":"validators","symbol":"model_validator","description":"Cross-field validation after fields parse.","helper":"Use mode='after' on BaseModel.","code":"@model_validator(mode='after')\ndef check(self): return self","error_tags":["ValidationError","v1_root_validator"],"related_ids":["pydantic:2.14:base_model:01"]}
{"index_id":"axum:0.8:router_route:01","language":"rust","framework":"axum","version":"0.8.1","kind":"symbol","topic":"routing","symbol":"Router::route","one_liner":"Register HTTP method handlers on a path.","helper":"Use {id} path syntax in axum 0.8.","code":"Router::new().route(\"/users/{id}\", get(handler))","error_tags":["path_syntax_colon"],"related_ids":[]}
"#;

        let records = parse_jsonl_str(jsonl).unwrap();
        assert_eq!(records.len(), 2);

        assert_eq!(records[0].pack_id, "python_pydantic_2_14");
        assert_eq!(records[0].language, "python");
        assert_eq!(records[0].framework, "pydantic");
        assert_eq!(records[0].version, "2.14");
        assert_eq!(records[0].kind, RecordKind::Recipe);

        // Second record omitted `pack_id` and used `one_liner` alias -> normalized automatically.
        assert_eq!(records[1].pack_id, "rust_axum_0_8");
        assert_eq!(records[1].version, "0.8");
        assert_eq!(
            records[1].description,
            "Register HTTP method handlers on a path."
        );
    }

    #[test]
    fn rejects_invalid_kind_or_missing_required_fields() {
        let bad_kind = r#"{"index_id":"x:1","language":"python","framework":"foo","version":"1.0","kind":"invalid","symbol":"bar","description":"d"}"#;
        assert!(parse_jsonl_str(bad_kind).is_err());

        let empty_symbol = r#"{"index_id":"x:1","language":"python","framework":"foo","version":"1.0","kind":"symbol","symbol":"   ","description":"d"}"#;
        assert!(parse_jsonl_str(empty_symbol).is_err());
    }

    #[test]
    fn handles_empty_starter_jsonl_file() {
        let empty = parse_jsonl_str("\n   \n").unwrap();
        assert!(empty.is_empty());
    }

    #[test]
    fn normalizes_colon_slash_and_patch_pack_ids_and_multi_pack_filters() {
        let jsonl = r#"
{"index_id":"pkg:2.14:a:01","pack_id":"python:pydantic:2.14","language":"python","framework":"pydantic","version":"2.14","kind":"symbol","symbol":"A","description":"desc"}
{"index_id":"pkg:2.14:b:01","pack_id":"python/pydantic/2.14.4","language":"python","framework":"pydantic","version":"2.14.4","kind":"symbol","symbol":"B","description":"desc"}
"#;
        let recs = parse_jsonl_str(jsonl).unwrap();
        assert_eq!(recs[0].pack_id, "python_pydantic_2_14");
        assert_eq!(recs[1].pack_id, "python_pydantic_2_14");

        let single = SearchFilter::for_pack("python:pydantic:2.14");
        assert_eq!(single.pack_id.as_deref(), Some("python_pydantic_2_14"));
        assert_eq!(single.effective_pack_ids(), vec!["python_pydantic_2_14"]);

        let multi = SearchFilter::for_packs([
            "python:httpx:0.28",
            "python_pydantic_2_14",
            "python:pydantic:2.14",
        ]);
        assert_eq!(multi.pack_id, None);
        assert_eq!(
            multi.effective_pack_ids(),
            vec!["python_httpx_0_28", "python_pydantic_2_14"]
        );
    }
}
