pub mod db;
pub mod reranker;
pub mod schema;
pub mod tantivy_idx;
pub mod tokenizer;

use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result, bail};
use chrono::Utc;

pub use db::{DEFAULT_MAX_PREREQUISITES, RerankLogEntry, RerankLogRecord, SearchDb, SearchPhase};
pub use reranker::{LexicalRerankerWeights, LexicalSymbolReranker, RankedCandidate, Reranker, SearchCandidate};
pub use schema::{
    BuildSnippet, PackMetadata, PlanHit, RecordKind, RepairHit, SearchFilter, SnippetRecord,
    canonical_pack_id, load_jsonl_file, normalize_pack_id, normalize_version_string,
    parse_jsonl_str,
};
pub use tantivy_idx::{SnippetIndexFields, TantivySnippetIndex, build_snippet_schema};
pub use tokenizer::{CODE_TOKENIZER_NAME, CodeTokenizer, tokenize_code_terms};

use crate::sisu_specs::shards::{
    list_unpacked_shards, pack_shard_archive, project_shards_dir, unpack_shard_archive,
};
use crate::sisu_specs::workspace_state::SISU_DIR_NAME;

/// Canonical filename embedded inside `.tar.zst` shard archives so SQLite can
/// hydrate full [`SnippetRecord`] rows (including `description`, `helper`,
/// `code`, `error_tags`, and `related_ids`) immediately on unpack.
pub const SHARD_SNIPPETS_FILENAME: &str = "snippets.jsonl";
/// Canonical metadata filename embedded inside `.tar.zst` shard archives.
pub const SHARD_META_FILENAME: &str = "pack_meta.json";
/// Workspace-local SQLite search database filename under `.sisu/`.
pub const WORKSPACE_DB_FILENAME: &str = "sisu.db";
/// Workspace-local merged Tantivy index directory under `.sisu/`.
pub const WORKSPACE_INDEX_DIRNAME: &str = "search_index";

/// Result returned by [`SisuSearchEngine::plan_lookup`] (lightweight metadata +
/// telemetry log ID).
#[derive(Debug, Clone)]
pub struct PlanLookupResult {
    pub hits: Vec<PlanHit>,
    pub candidate_count: usize,
    pub log_id: i64,
}

/// Result returned by [`SisuSearchEngine::build_fetch`] (primary snippet + up to
/// 2 1-hop prerequisites + telemetry log ID).
#[derive(Debug, Clone)]
pub struct BuildFetchResult {
    pub snippet: BuildSnippet,
    pub log_id: i64,
}

/// Result returned by [`SisuSearchEngine::repair_lookup`] (full diagnostic hits +
/// telemetry log ID).
#[derive(Debug, Clone)]
pub struct RepairLookupResult {
    pub hits: Vec<RepairHit>,
    pub candidate_count: usize,
    pub log_id: i64,
}

/// Unified language/framework-agnostic search engine combining:
/// - `rusqlite` (`SearchDb`) for pack metadata, O(1) snippet + 1-hop prerequisite
///   lookups, and `rerank_logs` telemetry
/// - `tantivy` (`0.27.0`) (`TantivySnippetIndex`) with `code_tok` identifier tokenization
/// - Pluggable [`Reranker`] (defaults to [`LexicalSymbolReranker`])
pub struct SisuSearchEngine {
    db: SearchDb,
    index: TantivySnippetIndex,
    reranker: Box<dyn Reranker>,
}

impl SisuSearchEngine {
    /// Open or create a persistent search engine backed by SQLite at `db_path`
    /// and a Tantivy index directory at `index_dir`.
    ///
    /// If `index_dir` already points to an unpacked shard (containing
    /// `snippets.jsonl` or stored Tantivy documents) whose pack is missing from
    /// SQLite, full [`SnippetRecord`] rows are hydrated into `SearchDb`
    /// automatically so `plan_lookup`, `build_fetch`, and `repair_lookup` work
    /// immediately on a fresh SQLite database without manual pre-seeding.
    pub fn open(db_path: &Path, index_dir: &Path) -> Result<Self> {
        let mut db = SearchDb::open(db_path)?;
        let mut index = TantivySnippetIndex::open_or_create(index_dir)?;

        let has_shard_payload = index_dir.join(SHARD_SNIPPETS_FILENAME).is_file()
            || index_dir.join(SHARD_META_FILENAME).is_file()
            || index.total_docs() > 0;
        if has_shard_payload {
            if let Ok((meta, records)) = load_records_from_unpacked_shard(index_dir) {
                let db_needs_hydrate = match db.get_pack(&meta.pack_id)? {
                    Some(existing) => existing.record_count != records.len(),
                    None => true,
                };
                if db_needs_hydrate {
                    db.upsert_pack(&meta, &records)?;
                }
                if index.count_pack_docs(&meta.pack_id)? == 0 && !records.is_empty() {
                    index.upsert_pack(&meta.pack_id, &records)?;
                }
            }
        }

        Ok(Self {
            db,
            index,
            reranker: Box::new(LexicalSymbolReranker::default()),
        })
    }

    /// Open a workspace's persistent search store (`<project_dir>/.sisu/sisu.db`
    /// and `<project_dir>/.sisu/search_index/`) and hydrate every unpacked shard
    /// under `<project_dir>/.sisu/shards/` into SQLite and Tantivy.
    pub fn open_workspace(project_dir: &Path) -> Result<Self> {
        let sisu_dir = project_dir.join(SISU_DIR_NAME);
        let db_path = sisu_dir.join(WORKSPACE_DB_FILENAME);
        let index_dir = sisu_dir.join(WORKSPACE_INDEX_DIRNAME);
        let mut engine = Self::open(&db_path, &index_dir)?;
        let _ = engine.hydrate_workspace_shards(project_dir)?;
        Ok(engine)
    }

    /// Hydrate a single unpacked shard directory (containing `snippets.jsonl`
    /// and/or a Tantivy index) into both SQLite (`SearchDb`) and this engine's
    /// Tantivy index.
    pub fn hydrate_unpacked_shard(&mut self, shard_dir: &Path) -> Result<PackMetadata> {
        let (meta, records) = load_records_from_unpacked_shard(shard_dir)?;
        self.db.upsert_pack(&meta, &records)?;
        self.index.upsert_pack(&meta.pack_id, &records)?;
        Ok(meta)
    }

    /// Unpack a `.tar.zst` shard archive into `target_dir` and immediately
    /// hydrate all full [`SnippetRecord`] rows into SQLite and Tantivy.
    pub fn unpack_and_hydrate_shard(
        &mut self,
        archive_path: &Path,
        target_dir: &Path,
        shard_id: &str,
    ) -> Result<PackMetadata> {
        let canonical = normalize_pack_id(shard_id);
        let effective_id = if canonical.is_empty() {
            shard_id.trim().to_owned()
        } else {
            canonical
        };
        unpack_shard_archive(archive_path, target_dir, &effective_id)?;
        self.hydrate_unpacked_shard(target_dir)
    }

    /// Scan `<project_dir>/.sisu/shards/` in deterministic sorted order and
    /// hydrate any unpacked shard directories into SQLite and Tantivy when
    /// missing or out of sync.
    pub fn hydrate_workspace_shards(&mut self, project_dir: &Path) -> Result<Vec<PackMetadata>> {
        let shards_root = project_shards_dir(project_dir);
        let shard_names = list_unpacked_shards(project_dir)?;
        let mut hydrated = Vec::new();

        for name in shard_names {
            let shard_dir = shards_root.join(&name);
            let looks_like_search_shard = shard_dir.join(SHARD_SNIPPETS_FILENAME).is_file()
                || shard_dir.join(SHARD_META_FILENAME).is_file()
                || shard_dir.join("meta.json").is_file();
            if !looks_like_search_shard {
                continue;
            }

            // Skip non-search placeholder directories (e.g. unit-test mock shards
            // containing only a dummy `meta.json` that isn't a Tantivy index).
            let Ok((meta, records)) = load_records_from_unpacked_shard(&shard_dir) else {
                continue;
            };
            if records.is_empty() {
                continue;
            }

            let db_in_sync = self
                .db
                .get_pack(&meta.pack_id)?
                .is_some_and(|p| p.record_count == records.len());
            let idx_in_sync = self.index.count_pack_docs(&meta.pack_id)? == records.len() as u64;

            if !db_in_sync {
                self.db.upsert_pack(&meta, &records)?;
            }
            if !idx_in_sync {
                self.index.upsert_pack(&meta.pack_id, &records)?;
            }
            hydrated.push(meta);
        }

        Ok(hydrated)
    }

    /// Create an isolated in-memory search engine (SQLite `:memory:` + Tantivy RAM).
    pub fn open_in_memory() -> Result<Self> {
        let db = SearchDb::open_in_memory()?;
        let index = TantivySnippetIndex::in_memory()?;
        Ok(Self {
            db,
            index,
            reranker: Box::new(LexicalSymbolReranker::default()),
        })
    }

    /// Swap the active reranker implementation (e.g. for custom/trained rerankers).
    pub fn with_reranker(mut self, reranker: Box<dyn Reranker>) -> Self {
        self.reranker = reranker;
        self
    }

    pub fn db(&self) -> &SearchDb {
        &self.db
    }

    pub fn reranker_name(&self) -> &'static str {
        self.reranker.name()
    }

    /// Load, validate, and ingest a `.jsonl` pack file into both SQLite and Tantivy.
    pub fn ingest_jsonl_file(&mut self, path: &Path) -> Result<PackMetadata> {
        let records = load_jsonl_file(path)?;
        self.ingest_records(&records, Some(path))
    }

    /// Parse, validate, and ingest JSONL content into both SQLite and Tantivy.
    pub fn ingest_jsonl_str(
        &mut self,
        raw: &str,
        source_label: Option<&str>,
    ) -> Result<PackMetadata> {
        let records = parse_jsonl_str(raw)?;
        let source_path = source_label.map(Path::new);
        self.ingest_records(&records, source_path)
    }

    /// Ingest validated records belonging to a single pack into SQLite and Tantivy.
    pub fn ingest_records(
        &mut self,
        records: &[SnippetRecord],
        source_path: Option<&Path>,
    ) -> Result<PackMetadata> {
        if records.is_empty() {
            bail!(
                "cannot ingest empty JSONL pack{}",
                source_path
                    .map(|p| format!(" ({})", p.display()))
                    .unwrap_or_default()
            );
        }

        let mut normalized = Vec::with_capacity(records.len());
        for rec in records {
            let mut cloned = rec.clone();
            cloned.normalize_and_validate()?;
            normalized.push(cloned);
        }

        let first = &normalized[0];
        let pack_id = first.pack_id.clone();
        if let Some(mismatch) = normalized.iter().find(|r| r.pack_id != pack_id) {
            bail!(
                "mixed pack_id values in single pack ingestion ('{}' vs '{}' on record '{}')",
                pack_id,
                mismatch.pack_id,
                mismatch.index_id
            );
        }

        let meta = PackMetadata {
            pack_id: pack_id.clone(),
            language: first.language.clone(),
            framework: first.framework.clone(),
            version: first.version.clone(),
            record_count: normalized.len(),
            source_path: source_path.map(|p| p.display().to_string()),
            indexed_at: Utc::now().to_rfc3339(),
        };

        self.db.upsert_pack(&meta, &normalized)?;
        self.index.upsert_pack(&pack_id, &normalized)?;
        Ok(meta)
    }

    /// Mode 1 — `plan_lookup`:
    /// Boosted on `symbol`, `description`, and `helper` (low `code` weight).
    /// Returns lightweight metadata ONLY (`index_id`, `symbol`, `desc`, `helper`, `kind`, `score`)
    /// and logs candidates/selections to `rerank_logs`.
    pub fn plan_lookup(
        &self,
        query: &str,
        filter: &SearchFilter,
        top_k: usize,
    ) -> Result<PlanLookupResult> {
        let candidate_limit = (top_k.saturating_mul(4)).max(16);
        let raw_hits = self
            .index
            .search_plan_candidates(query, filter, candidate_limit)?;

        let (candidates, candidate_ids) = self.hydrate_candidates(raw_hits)?;
        let candidate_count = candidates.len();
        let ranked = self
            .reranker
            .rerank(SearchPhase::Plan, query, candidates, top_k);

        let hits: Vec<PlanHit> = ranked
            .iter()
            .map(|r| r.record.to_plan_hit(r.final_score))
            .collect();
        let selected_ids: Vec<String> = hits.iter().map(|h| h.index_id.clone()).collect();
        let log_pack_id = resolve_log_pack_id(filter, ranked.first().map(|r| r.record.pack_id.as_str()));

        let log_id = self.db.log_rerank(&RerankLogEntry {
            pack_id: log_pack_id,
            phase: SearchPhase::Plan,
            query: query.to_owned(),
            candidate_ids,
            selected_ids,
            checker_passed: None,
        })?;

        Ok(PlanLookupResult {
            hits,
            candidate_count,
            log_id,
        })
    }

    /// Mode 2 — `build_fetch`:
    /// Exact O(1) lookup by `index_id` in SQLite plus up to two 1-hop
    /// `related_ids` prerequisite snippets. Logs the fetch to `rerank_logs`.
    pub fn build_fetch(&self, index_id: &str) -> Result<Option<BuildFetchResult>> {
        let Some(snippet) = self
            .db
            .fetch_with_prerequisites(index_id, DEFAULT_MAX_PREREQUISITES)?
        else {
            return Ok(None);
        };

        let mut selected_ids = vec![snippet.primary.index_id.clone()];
        selected_ids.extend(snippet.prerequisites.iter().map(|p| p.index_id.clone()));

        let log_id = self.db.log_rerank(&RerankLogEntry {
            pack_id: snippet.primary.pack_id.clone(),
            phase: SearchPhase::Build,
            query: index_id.to_owned(),
            candidate_ids: selected_ids.clone(),
            selected_ids,
            checker_passed: None,
        })?;

        Ok(Some(BuildFetchResult { snippet, log_id }))
    }

    /// Mode 3 — `repair_lookup`:
    /// Boosted on `error_tags` and `symbol` with an explicit bonus for `gotcha`
    /// entries. Returns full snippets (`code`, `error_tags`, `related_ids`) and
    /// logs telemetry to `rerank_logs`.
    pub fn repair_lookup(
        &self,
        query: &str,
        filter: &SearchFilter,
        top_k: usize,
    ) -> Result<RepairLookupResult> {
        let candidate_limit = (top_k.saturating_mul(4)).max(16);
        let raw_hits = self
            .index
            .search_repair_candidates(query, filter, candidate_limit)?;

        let (candidates, candidate_ids) = self.hydrate_candidates(raw_hits)?;
        let candidate_count = candidates.len();
        let ranked = self
            .reranker
            .rerank(SearchPhase::Repair, query, candidates, top_k);

        let hits: Vec<RepairHit> = ranked
            .iter()
            .map(|r| r.record.to_repair_hit(r.final_score))
            .collect();
        let selected_ids: Vec<String> = hits.iter().map(|h| h.index_id.clone()).collect();
        let log_pack_id = resolve_log_pack_id(filter, ranked.first().map(|r| r.record.pack_id.as_str()));

        let log_id = self.db.log_rerank(&RerankLogEntry {
            pack_id: log_pack_id,
            phase: SearchPhase::Repair,
            query: query.to_owned(),
            candidate_ids,
            selected_ids,
            checker_passed: None,
        })?;

        Ok(RepairLookupResult {
            hits,
            candidate_count,
            log_id,
        })
    }

    /// Record whether deterministic verification passed after applying a logged
    /// search retrieval (feeds future reranker training data in `rerank_logs`).
    pub fn record_checker_outcome(&self, log_id: i64, checker_passed: bool) -> Result<bool> {
        self.db.update_rerank_outcome(log_id, checker_passed)
    }

    fn hydrate_candidates(
        &self,
        raw_hits: Vec<(String, f32)>,
    ) -> Result<(Vec<SearchCandidate>, Vec<String>)> {
        let mut candidates = Vec::with_capacity(raw_hits.len());
        let mut candidate_ids = Vec::with_capacity(raw_hits.len());

        for (index_id, bm25_score) in raw_hits {
            if let Some(record) = self.db.get_snippet(&index_id)? {
                candidate_ids.push(index_id);
                candidates.push(SearchCandidate { record, bm25_score });
            }
        }
        Ok((candidates, candidate_ids))
    }
}

/// Load canonical [`PackMetadata`] and full [`SnippetRecord`] rows from an
/// unpacked shard directory.
///
/// Prefers lossless `snippets.jsonl` when present and falls back cleanly to
/// reading stored Tantivy documents for older archives that lack `snippets.jsonl`.
pub fn load_records_from_unpacked_shard(
    shard_dir: &Path,
) -> Result<(PackMetadata, Vec<SnippetRecord>)> {
    if !shard_dir.is_dir() {
        bail!(
            "unpacked shard directory does not exist: {}",
            shard_dir.display()
        );
    }

    let snippets_path = shard_dir.join(SHARD_SNIPPETS_FILENAME);
    let mut records = if snippets_path.is_file() {
        load_jsonl_file(&snippets_path)?
    } else if shard_dir.join("meta.json").is_file() {
        let idx = TantivySnippetIndex::open_or_create(shard_dir)?;
        idx.export_all_records()?
    } else {
        bail!(
            "unpacked shard directory {} contains neither {} nor a Tantivy index",
            shard_dir.display(),
            SHARD_SNIPPETS_FILENAME
        );
    };

    if records.is_empty() {
        bail!(
            "unpacked shard directory {} contains zero snippet records",
            shard_dir.display()
        );
    }

    let meta_path = shard_dir.join(SHARD_META_FILENAME);
    let mut meta = if meta_path.is_file() {
        let raw = std::fs::read_to_string(&meta_path)
            .with_context(|| format!("failed to read {}", meta_path.display()))?;
        let mut parsed: PackMetadata = serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse {}", meta_path.display()))?;
        let canonical = canonical_pack_id(&parsed.language, &parsed.framework, &parsed.version);
        let norm_meta = normalize_pack_id(&parsed.pack_id);
        parsed.pack_id = if norm_meta.is_empty() || norm_meta == canonical {
            canonical
        } else {
            norm_meta
        };
        parsed.record_count = records.len();
        parsed
    } else {
        let first = &records[0];
        PackMetadata {
            pack_id: first.pack_id.clone(),
            language: first.language.clone(),
            framework: first.framework.clone(),
            version: first.version.clone(),
            record_count: records.len(),
            source_path: Some(shard_dir.display().to_string()),
            indexed_at: Utc::now().to_rfc3339(),
        }
    };

    // Align every record's pack_id to the canonical pack metadata ID.
    let canonical_id = normalize_pack_id(&meta.pack_id);
    if !canonical_id.is_empty() {
        meta.pack_id = canonical_id.clone();
        for rec in &mut records {
            rec.pack_id = canonical_id.clone();
        }
    }

    Ok((meta, records))
}

/// Compile a JSONL pack file into a Tantivy index + canonical `snippets.jsonl` +
/// `pack_meta.json` and pack it into a compressed `.tar.zst` framework shard
/// archive ready for `sisu_specs::shards` lazy unpacking and immediate SQLite
/// hydration.
pub fn build_shard_archive_from_jsonl(
    jsonl_path: &Path,
    output_archive: &Path,
) -> Result<PackMetadata> {
    let records = load_jsonl_file(jsonl_path)?;
    if records.is_empty() {
        bail!(
            "cannot build shard archive from empty JSONL file {}",
            jsonl_path.display()
        );
    }

    let first = &records[0];
    let pack_id = first.pack_id.clone();
    if let Some(mismatch) = records.iter().find(|r| r.pack_id != pack_id) {
        bail!(
            "mixed pack_id values in JSONL pack {} ('{}' vs '{}' on record '{}')",
            jsonl_path.display(),
            pack_id,
            mismatch.pack_id,
            mismatch.index_id
        );
    }

    let staging = std::env::temp_dir().join(format!(
        "sisu-build-shard-{pack_id}-{}-{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or_default()
    ));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging)
        .with_context(|| format!("failed to create staging dir {}", staging.display()))?;

    let build_res = (|| -> Result<PackMetadata> {
        let mut idx = TantivySnippetIndex::open_or_create(&staging)?;
        idx.upsert_pack(&pack_id, &records)?;
        drop(idx);

        // Embed canonical normalized JSONL so unpacking into a fresh SQLite DB
        // hydrates full SnippetRecord rows losslessly without manual pre-seeding.
        let mut snippets_file = std::fs::File::create(staging.join(SHARD_SNIPPETS_FILENAME))?;
        for rec in &records {
            let line = serde_json::to_string(rec)?;
            writeln!(snippets_file, "{line}")?;
        }
        snippets_file.flush()?;

        let meta = PackMetadata {
            pack_id: pack_id.clone(),
            language: first.language.clone(),
            framework: first.framework.clone(),
            version: first.version.clone(),
            record_count: records.len(),
            source_path: Some(jsonl_path.display().to_string()),
            indexed_at: Utc::now().to_rfc3339(),
        };
        let meta_json = serde_json::to_string_pretty(&meta)?;
        std::fs::write(staging.join(SHARD_META_FILENAME), meta_json)?;

        pack_shard_archive(&staging, output_archive)?;
        Ok(meta)
    })();

    let _ = std::fs::remove_dir_all(&staging);
    build_res
}

fn resolve_log_pack_id(filter: &SearchFilter, top_pack_id: Option<&str>) -> String {
    let packs = filter.effective_pack_ids();
    if packs.len() == 1 {
        return packs[0].clone();
    }
    if let Some(pid) = top_pack_id {
        return normalize_pack_id(pid);
    }
    if packs.len() > 1 {
        return format!("multi:{}", packs.join(","));
    }
    match (
        filter.language.as_deref(),
        filter.framework.as_deref(),
        filter.version.as_deref(),
    ) {
        (Some(l), Some(f), Some(v)) => canonical_pack_id(l, f, v),
        _ => "all".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sisu_specs::shards::unpack_shard_archive;

    const SAMPLE_PYDANTIC_PACK: &str = r#"
{"index_id":"pydantic:2.14:base_model:01","pack_id":"python_pydantic_2_14","language":"python","framework":"pydantic","version":"2.14","kind":"symbol","topic":"models","symbol":"BaseModel","description":"Base class for typed data validation models in Pydantic v2.","helper":"Subclass BaseModel and annotate fields with Python types.","code":"from pydantic import BaseModel\n\nclass User(BaseModel):\n    id: int\n    name: str","error_tags":["ValidationError"],"related_ids":[]}
{"index_id":"pydantic:2.14:field_config:01","pack_id":"python_pydantic_2_14","language":"python","framework":"pydantic","version":"2.14","kind":"symbol","topic":"fields","symbol":"Field","description":"Declare defaults, aliases, and constraints on BaseModel fields.","helper":"Use Field(gt=0) or Field(default_factory=list) for mutable defaults.","code":"from pydantic import BaseModel, Field\n\nclass Item(BaseModel):\n    price: float = Field(gt=0)","error_tags":["ValidationError","ValueError"],"related_ids":["pydantic:2.14:base_model:01"]}
{"index_id":"pydantic:2.14:config_dict:01","pack_id":"python_pydantic_2_14","language":"python","framework":"pydantic","version":"2.14","kind":"symbol","topic":"config","symbol":"ConfigDict","description":"Configure model behavior via model_config = ConfigDict(...).","helper":"Replaces inner class Config from Pydantic v1.","code":"from pydantic import BaseModel, ConfigDict\n\nclass StrictUser(BaseModel):\n    model_config = ConfigDict(extra='forbid')","error_tags":["ConfigError"],"related_ids":[]}
{"index_id":"pydantic:2.14:model_validator_after:01","pack_id":"python_pydantic_2_14","language":"python","framework":"pydantic","version":"2.14","kind":"recipe","topic":"validators","symbol":"model_validator","description":"Runs cross-field validation after individual fields are parsed and typed.","helper":"Use @model_validator(mode='after') when validating relationships between multiple fields.","code":"from pydantic import BaseModel, model_validator\n\nclass DateRange(BaseModel):\n    start: int\n    end: int\n\n    @model_validator(mode='after')\n    def check_order(self):\n        if self.end < self.start:\n            raise ValueError('end must be >= start')\n        return self","error_tags":["ValidationError","ValueError"],"related_ids":["pydantic:2.14:base_model:01","pydantic:2.14:field_config:01","pydantic:2.14:config_dict:01"]}
{"index_id":"pydantic:2.14:v1_root_validator_gotcha:01","pack_id":"python_pydantic_2_14","language":"python","framework":"pydantic","version":"2.14","kind":"gotcha","topic":"migration","symbol":"model_validator","description":"Pydantic v1 @root_validator is removed in v2; migrate to @model_validator.","helper":"Replace @root_validator with @model_validator(mode='after') or mode='before'.","code":"from pydantic import BaseModel, model_validator\n\nclass Fixed(BaseModel):\n    a: int\n    @model_validator(mode='after')\n    def check(self): return self","error_tags":["PydanticUserError","root_validator","v1_root_validator"],"related_ids":["pydantic:2.14:model_validator_after:01"]}
{"index_id":"pydantic:2.14:model_dump_gotcha:01","pack_id":"python_pydantic_2_14","language":"python","framework":"pydantic","version":"2.14","kind":"gotcha","topic":"serialization","symbol":"model_dump","description":"Pydantic v1 .dict() is replaced by .model_dump() in v2.","helper":"Call instance.model_dump() or instance.model_dump_json() instead of .dict()/.json().","code":"payload = user.model_dump()","error_tags":["AttributeError","dict","model_dump"],"related_ids":["pydantic:2.14:base_model:01"]}
"#;

    #[test]
    fn executes_plan_build_and_repair_modes_end_to_end_with_telemetry() {
        let mut engine = SisuSearchEngine::open_in_memory().unwrap();
        let meta = engine
            .ingest_jsonl_str(SAMPLE_PYDANTIC_PACK, Some("pydantic_2_14.jsonl"))
            .unwrap();
        assert_eq!(meta.pack_id, "python_pydantic_2_14");
        assert_eq!(meta.record_count, 6);

        let filter = SearchFilter::for_pack("python_pydantic_2_14");

        // 1. Plan mode: returns lightweight metadata (index_id, symbol, desc, helper) only.
        let plan = engine
            .plan_lookup("cross field model_validator date range", &filter, 3)
            .unwrap();
        assert!(!plan.hits.is_empty());
        assert_eq!(
            plan.hits[0].index_id,
            "pydantic:2.14:model_validator_after:01"
        );
        assert_eq!(plan.hits[0].symbol, "model_validator");
        assert!(plan.hits[0].desc.contains("cross-field"));
        assert!(plan.hits[0].helper.contains("mode='after'"));

        // 2. Build mode: exact O(1) lookup + capped at 2 1-hop related_ids prerequisites.
        let built = engine
            .build_fetch("pydantic:2.14:model_validator_after:01")
            .unwrap()
            .unwrap();
        assert_eq!(built.snippet.primary.symbol, "model_validator");
        assert!(built.snippet.primary.code.contains("class DateRange"));
        assert_eq!(built.snippet.prerequisites.len(), 2);
        assert_eq!(
            built.snippet.prerequisites[0].index_id,
            "pydantic:2.14:base_model:01"
        );
        assert_eq!(
            built.snippet.prerequisites[1].index_id,
            "pydantic:2.14:field_config:01"
        );

        // 3. Repair mode: boosts error_tags + symbol + gotcha bonus on raw stderr.
        let repair = engine
            .repair_lookup(
                "PydanticUserError: `root_validator` is deprecated in v2",
                &filter,
                2,
            )
            .unwrap();
        assert!(!repair.hits.is_empty());
        assert_eq!(
            repair.hits[0].index_id,
            "pydantic:2.14:v1_root_validator_gotcha:01"
        );
        assert_eq!(repair.hits[0].kind, RecordKind::Gotcha);
        assert!(repair.hits[0].code.contains("@model_validator"));

        // Verify checker outcome recording & rerank_logs telemetry persistence.
        assert!(engine.record_checker_outcome(repair.log_id, true).unwrap());
        let logs = engine
            .db()
            .list_rerank_logs(Some("python_pydantic_2_14"), 10)
            .unwrap();
        assert_eq!(logs.len(), 3);
        assert_eq!(logs[0].phase, SearchPhase::Repair);
        assert_eq!(logs[0].checker_passed, Some(true));
        assert_eq!(logs[1].phase, SearchPhase::Build);
        assert_eq!(logs[2].phase, SearchPhase::Plan);
    }

    #[test]
    fn builds_tar_zst_shard_archive_and_reopens_after_unpacking() {
        let root = std::env::temp_dir().join(format!(
            "sisu-search-shard-roundtrip-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let jsonl_path = root.join("pydantic_2_14.jsonl");
        std::fs::write(&jsonl_path, SAMPLE_PYDANTIC_PACK).unwrap();

        let archive_path = root.join("python_pydantic_2_14.tar.zst");
        let meta = build_shard_archive_from_jsonl(&jsonl_path, &archive_path).unwrap();
        assert_eq!(meta.pack_id, "python_pydantic_2_14");
        assert!(archive_path.is_file());

        // Unpack into a project's `.sisu/shards/python_pydantic_2_14/` and search directly.
        let unpacked_dir = root.join("project/.sisu/shards/python_pydantic_2_14");
        let extracted =
            unpack_shard_archive(&archive_path, &unpacked_dir, "python_pydantic_2_14").unwrap();
        assert!(extracted > 0);

        let idx = TantivySnippetIndex::open_or_create(&unpacked_dir).unwrap();
        let hits = idx
            .search_repair_candidates(
                "AttributeError object has no attribute dict",
                &SearchFilter::for_pack("python_pydantic_2_14"),
                2,
            )
            .unwrap();
        assert_eq!(hits[0].0, "pydantic:2.14:model_dump_gotcha:01");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn isolates_multiple_languages_and_frameworks_generically_in_one_engine() {
        let mut engine = SisuSearchEngine::open_in_memory().unwrap();
        engine
            .ingest_jsonl_str(SAMPLE_PYDANTIC_PACK, Some("pydantic_2_14.jsonl"))
            .unwrap();

        let axum_pack = r#"
{"index_id":"axum:0.8:router_route:01","language":"rust","framework":"axum","version":"0.8","kind":"symbol","topic":"routing","symbol":"Router::route","description":"Attach HTTP method handlers to a route path.","helper":"Axum 0.8 uses {id} syntax instead of :id.","code":"Router::new().route(\"/users/{id}\", get(show_user))","error_tags":["PathSyntaxError","colon_param"],"related_ids":[]}
{"index_id":"axum:0.8:path_syntax_gotcha:01","language":"rust","framework":"axum","version":"0.8","kind":"gotcha","topic":"migration","symbol":"Router::route","description":"Axum 0.8 panics on ':id' path parameters; migrate to '{id}'.","helper":"Replace '/users/:id' with '/users/{id}'.","code":"Router::new().route(\"/users/{id}\", get(handler))","error_tags":["panic","PathSegments","colon_param"],"related_ids":["axum:0.8:router_route:01"]}
"#;
        let axum_meta = engine
            .ingest_jsonl_str(axum_pack, Some("axum_0_8.jsonl"))
            .unwrap();
        assert_eq!(axum_meta.pack_id, "rust_axum_0_8");
        assert_eq!(engine.db().list_packs().unwrap().len(), 2);

        // Query Rust/Axum with SearchFilter -> never leaks Python Pydantic records.
        let rust_filter = SearchFilter::for_framework("rust", "axum", Some("0.8.1".to_owned()));
        let rust_repair = engine
            .repair_lookup(
                "panic: PathSegments Router::route colon_param ':id'",
                &rust_filter,
                5,
            )
            .unwrap();
        assert!(!rust_repair.hits.is_empty());
        assert!(rust_repair
            .hits
            .iter()
            .all(|h| h.index_id.starts_with("axum:0.8:")));
        assert_eq!(rust_repair.hits[0].index_id, "axum:0.8:path_syntax_gotcha:01");

        // Query Python/Pydantic with SearchFilter -> never leaks Rust Axum records.
        let py_filter = SearchFilter::for_framework("python", "pydantic", Some("2.14".to_owned()));
        let py_plan = engine.plan_lookup("BaseModel Field", &py_filter, 5).unwrap();
        assert!(!py_plan.hits.is_empty());
        assert!(py_plan
            .hits
            .iter()
            .all(|h| h.index_id.starts_with("pydantic:2.14:")));
    }

    #[test]
    fn unpack_hydrates_fresh_sqlite_db_for_plan_build_and_repair_including_pydantic_fixture() {
        let root = std::env::temp_dir().join(format!(
            "sisu-search-fresh-hydrate-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        // Use the real repo fixture at `data/packs/python/pydantic_2_14.jsonl`.
        let fixture_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("data/packs/python/pydantic_2_14.jsonl");
        let loaded_records = load_jsonl_file(&fixture_path).unwrap();
        assert_eq!(loaded_records.len(), 31);
        assert!(loaded_records
            .iter()
            .all(|r| r.pack_id == "python_pydantic_2_14"));

        // Pack into `.tar.zst` archive.
        let archive_path = root.join("python_pydantic_2_14.tar.zst");
        let meta = build_shard_archive_from_jsonl(&fixture_path, &archive_path).unwrap();
        assert_eq!(meta.pack_id, "python_pydantic_2_14");
        assert_eq!(meta.record_count, 31);

        // Unpack into a brand-new project workspace and open a FRESH SQLite DB (zero pre-seeding).
        let project_dir = root.join("fresh-workspace");
        let unpacked_dir = project_dir.join(".sisu/shards/python_pydantic_2_14");
        unpack_shard_archive(&archive_path, &unpacked_dir, "python_pydantic_2_14").unwrap();
        assert!(unpacked_dir.join(SHARD_SNIPPETS_FILENAME).is_file());
        assert!(unpacked_dir.join(SHARD_META_FILENAME).is_file());

        // Path A: open fresh SQLite DB directly against the unpacked shard directory.
        let direct_db = root.join("fresh-direct.db");
        let direct_engine = SisuSearchEngine::open(&direct_db, &unpacked_dir).unwrap();
        assert_eq!(
            direct_engine
                .db()
                .get_pack("python:pydantic:2.14")
                .unwrap()
                .unwrap()
                .record_count,
            31
        );

        // Plan lookup works immediately on canonical AND colon-formatted pack filter.
        let plan_hits = direct_engine
            .plan_lookup(
                "partial update field not sent vs explicit JSON null",
                &SearchFilter::for_pack("python:pydantic:2.14"),
                3,
            )
            .unwrap();
        assert!(!plan_hits.hits.is_empty());
        assert!(
            plan_hits.hits[0].index_id == "pydantic:2.14:missing_sentinel:01"
                || plan_hits.hits[0].index_id == "pydantic:2.14:missing_union_constraints:01",
            "unexpected top plan hit: {:?}",
            plan_hits.hits
        );

        // Build fetch works immediately with strongest-first 1-hop `related_ids`.
        let ser_alias = direct_engine
            .build_fetch("pydantic:2.14:serialize_by_alias:01")
            .unwrap()
            .unwrap();
        assert!(ser_alias.snippet.primary.code.contains("serialize_by_alias=True"));
        assert_eq!(
            ser_alias
                .snippet
                .prerequisites
                .first()
                .map(|r| r.index_id.as_str()),
            Some("pydantic:2.14:validate_by_name_and_alias:01")
        );

        let extras_set = direct_engine
            .build_fetch("pydantic:2.14:model_fields_set_assigned_extras:01")
            .unwrap()
            .unwrap();
        assert_eq!(
            extras_set
                .snippet
                .prerequisites
                .first()
                .map(|r| r.index_id.as_str()),
            Some("pydantic:2.14:runtime_extra:01")
        );

        // Verify zero dangling related_ids across the entire fixture.
        for rec in &loaded_records {
            let built = direct_engine.build_fetch(&rec.index_id).unwrap().unwrap();
            assert!(
                built.snippet.missing_related_ids.is_empty(),
                "dangling related_ids on {}: {:?}",
                rec.index_id,
                built.snippet.missing_related_ids
            );
        }

        // Verify gotcha + specific diagnostic tags in Repair lookup.
        let both_false_repair = direct_engine
            .repair_lookup(
                "PydanticUserError validate-by-alias-and-name-false validate_by_alias validate_by_name",
                &SearchFilter::for_pack("python_pydantic_2_14"),
                3,
            )
            .unwrap();
        assert_eq!(
            both_false_repair.hits[0].index_id,
            "pydantic:2.14:validate_by_alias_and_name_false:01"
        );
        assert_eq!(both_false_repair.hits[0].kind, RecordKind::Gotcha);

        let extra_forbid_repair = direct_engine
            .repair_lookup(
                "ValidationError extra_forbidden Extra inputs are not permitted",
                &SearchFilter::for_pack("python_pydantic_2_14"),
                3,
            )
            .unwrap();
        assert_eq!(
            extra_forbid_repair.hits[0].index_id,
            "pydantic:2.14:runtime_extra:01"
        );

        let gt_repair = direct_engine
            .repair_lookup(
                "ValidationError greater_than Input should be greater than 0 limit",
                &SearchFilter::for_pack("python_pydantic_2_14"),
                3,
            )
            .unwrap();
        assert_eq!(
            gt_repair.hits[0].index_id,
            "pydantic:2.14:missing_union_constraints:01"
        );

        // Path B: open workspace engine (hydrates `.sisu/shards/*` into `.sisu/sisu.db` + `.sisu/search_index/`).
        let ws_engine = SisuSearchEngine::open_workspace(&project_dir).unwrap();
        let ws_plan = ws_engine
            .plan_lookup("UUID7 version-7", &SearchFilter::for_pack("python_pydantic_2_14"), 2)
            .unwrap();
        assert_eq!(ws_plan.hits[0].index_id, "pydantic:2.14:uuid7:01");

        // Path C: legacy unpacked shard without `snippets.jsonl` still hydrates from stored Tantivy docs.
        let legacy_dir = root.join("legacy-unpacked");
        unpack_shard_archive(&archive_path, &legacy_dir, "python_pydantic_2_14").unwrap();
        std::fs::remove_file(legacy_dir.join(SHARD_SNIPPETS_FILENAME)).unwrap();
        let legacy_db = root.join("legacy.db");
        let legacy_engine = SisuSearchEngine::open(&legacy_db, &legacy_dir).unwrap();
        let legacy_fetch = legacy_engine
            .build_fetch("pydantic:2.14:serialize_by_alias:01")
            .unwrap()
            .unwrap();
        assert_eq!(
            legacy_fetch
                .snippet
                .prerequisites
                .first()
                .map(|r| r.index_id.as_str()),
            Some("pydantic:2.14:validate_by_name_and_alias:01")
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
