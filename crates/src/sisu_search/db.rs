use std::fmt;
use std::path::Path;
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use chrono::Utc;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::sisu_search::schema::{
    BuildSnippet, PackMetadata, RecordKind, SnippetRecord, normalize_pack_id,
};

/// Default maximum number of 1-hop `related_ids` prerequisites attached by `build_fetch`.
pub const DEFAULT_MAX_PREREQUISITES: usize = 2;

/// Search execution phase recorded in `rerank_logs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchPhase {
    Plan,
    Build,
    Repair,
}

impl SearchPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Build => "build",
            Self::Repair => "repair",
        }
    }
}

impl fmt::Display for SearchPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SearchPhase {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "plan" => Ok(Self::Plan),
            "build" => Ok(Self::Build),
            "repair" => Ok(Self::Repair),
            other => bail!("invalid search phase '{other}' (expected plan|build|repair)"),
        }
    }
}

/// Telemetry input written to SQLite `rerank_logs` for future reranker training.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RerankLogEntry {
    pub pack_id: String,
    pub phase: SearchPhase,
    pub query: String,
    pub candidate_ids: Vec<String>,
    pub selected_ids: Vec<String>,
    pub checker_passed: Option<bool>,
}

/// Persisted telemetry row read back from SQLite `rerank_logs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RerankLogRecord {
    pub id: i64,
    pub pack_id: String,
    pub phase: SearchPhase,
    pub query: String,
    pub candidate_ids: Vec<String>,
    pub selected_ids: Vec<String>,
    pub checker_passed: Option<bool>,
    pub timestamp: String,
}

/// SQLite-backed storage for pack metadata, O(1) snippet & 1-hop prerequisite
/// fetches, and `rerank_logs` telemetry.
pub struct SearchDb {
    conn: Connection,
}

impl SearchDb {
    /// Open an existing database for inspection without creating or migrating it.
    pub fn open_read_only(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| {
                format!("failed to open SQLite database {} for inspection", path.display())
            })?;
        Ok(Self { conn })
    }

    /// Open or create a persistent SQLite search database at `path` (e.g. `.sisu/sisu.db`).
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("failed to create {}", parent.display()))?;
            }
        }
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open SQLite database {}", path.display()))?;
        let db = Self { conn };
        db.init_schema(true)?;
        Ok(db)
    }

    /// Open an isolated in-memory SQLite database (ideal for unit/integration tests).
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()
            .context("failed to open in-memory SQLite search database")?;
        let db = Self { conn };
        db.init_schema(false)?;
        Ok(db)
    }

    fn init_schema(&self, enable_wal: bool) -> Result<()> {
        self.conn
            .execute_batch("PRAGMA foreign_keys = ON;")
            .context("failed to enable SQLite foreign_keys pragma")?;
        if enable_wal {
            let _ = self.conn.execute_batch("PRAGMA journal_mode = WAL;");
        }

        self.conn
            .execute_batch(
                "
                CREATE TABLE IF NOT EXISTS packs (
                    pack_id      TEXT PRIMARY KEY,
                    language     TEXT NOT NULL,
                    framework    TEXT NOT NULL,
                    version      TEXT NOT NULL,
                    record_count INTEGER NOT NULL DEFAULT 0,
                    source_path  TEXT,
                    indexed_at   TEXT NOT NULL
                );

                CREATE TABLE IF NOT EXISTS snippets (
                    index_id           TEXT PRIMARY KEY,
                    pack_id            TEXT NOT NULL REFERENCES packs(pack_id) ON DELETE CASCADE,
                    language           TEXT NOT NULL,
                    framework          TEXT NOT NULL,
                    version            TEXT NOT NULL,
                    exact_version_seen TEXT,
                    kind               TEXT NOT NULL CHECK (kind IN ('symbol', 'recipe', 'gotcha')),
                    topic              TEXT NOT NULL,
                    symbol             TEXT NOT NULL,
                    description        TEXT NOT NULL,
                    helper             TEXT NOT NULL,
                    code               TEXT NOT NULL,
                    error_tags_json    TEXT NOT NULL,
                    related_ids_json   TEXT NOT NULL,
                    updated_at         TEXT
                );

                CREATE INDEX IF NOT EXISTS idx_snippets_pack ON snippets(pack_id);
                CREATE INDEX IF NOT EXISTS idx_snippets_lang_fw_ver
                    ON snippets(language, framework, version);

                CREATE TABLE IF NOT EXISTS rerank_logs (
                    id                 INTEGER PRIMARY KEY AUTOINCREMENT,
                    pack_id            TEXT NOT NULL,
                    phase              TEXT NOT NULL CHECK (phase IN ('plan', 'build', 'repair')),
                    query              TEXT NOT NULL,
                    candidate_ids_json TEXT NOT NULL,
                    selected_ids_json  TEXT NOT NULL,
                    checker_passed     INTEGER,
                    timestamp          TEXT NOT NULL
                );

                CREATE INDEX IF NOT EXISTS idx_rerank_logs_pack_phase
                    ON rerank_logs(pack_id, phase);
                ",
            )
            .context("failed to initialize sisu_search SQLite schema")?;

        Ok(())
    }

    /// Atomically upsert a pack's metadata and replace its snippets in SQLite.
    pub fn upsert_pack(&mut self, meta: &PackMetadata, records: &[SnippetRecord]) -> Result<usize> {
        let canonical_id = normalize_pack_id(&meta.pack_id);
        let pack_id = if canonical_id.is_empty() {
            meta.pack_id.trim().to_owned()
        } else {
            canonical_id
        };

        let tx = self
            .conn
            .transaction()
            .context("failed to begin SQLite pack transaction")?;

        tx.execute(
            "INSERT INTO packs (pack_id, language, framework, version, record_count, source_path, indexed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(pack_id) DO UPDATE SET
                 language = excluded.language,
                 framework = excluded.framework,
                 version = excluded.version,
                 record_count = excluded.record_count,
                 source_path = excluded.source_path,
                 indexed_at = excluded.indexed_at",
            params![
                pack_id,
                meta.language,
                meta.framework,
                meta.version,
                records.len() as i64,
                meta.source_path,
                meta.indexed_at,
            ],
        )
        .with_context(|| format!("failed to upsert pack '{pack_id}'"))?;

        // Remove stale snippets belonging to this pack before inserting fresh records.
        tx.execute("DELETE FROM snippets WHERE pack_id = ?1", params![pack_id])
            .with_context(|| format!("failed to clear previous snippets for '{pack_id}'"))?;

        {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO snippets (
                    index_id, pack_id, language, framework, version, exact_version_seen,
                    kind, topic, symbol, description, helper, code,
                    error_tags_json, related_ids_json, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            )?;

            for rec in records {
                let error_tags_json = serde_json::to_string(&rec.error_tags)?;
                let related_ids_json = serde_json::to_string(&rec.related_ids)?;
                stmt.execute(params![
                    rec.index_id,
                    pack_id,
                    rec.language,
                    rec.framework,
                    rec.version,
                    rec.exact_version_seen,
                    rec.kind.as_str(),
                    rec.topic,
                    rec.symbol,
                    rec.description,
                    rec.helper,
                    rec.code,
                    error_tags_json,
                    related_ids_json,
                    rec.updated_at,
                ])
                .with_context(|| format!("failed to insert snippet '{}'", rec.index_id))?;
            }
        }

        tx.commit().context("failed to commit SQLite pack upsert")?;
        Ok(records.len())
    }

    /// Retrieve pack metadata by `pack_id` (normalized automatically).
    pub fn get_pack(&self, pack_id: &str) -> Result<Option<PackMetadata>> {
        let canonical = normalize_pack_id(pack_id);
        let lookup = if canonical.is_empty() {
            pack_id.trim().to_owned()
        } else {
            canonical
        };
        let mut stmt = self.conn.prepare(
            "SELECT pack_id, language, framework, version, record_count, source_path, indexed_at
             FROM packs WHERE pack_id = ?1",
        )?;
        stmt.query_row(params![lookup], row_to_pack_metadata)
            .optional()
            .context("failed to query pack metadata")
    }

    /// List all registered packs ordered by `pack_id`.
    pub fn list_packs(&self) -> Result<Vec<PackMetadata>> {
        let mut stmt = self.conn.prepare(
            "SELECT pack_id, language, framework, version, record_count, source_path, indexed_at
             FROM packs ORDER BY pack_id ASC",
        )?;
        let rows = stmt.query_map([], row_to_pack_metadata)?;
        let mut packs = Vec::new();
        for row in rows {
            packs.push(row?);
        }
        Ok(packs)
    }

    /// O(1) primary-key lookup of a single [`SnippetRecord`] by `index_id`.
    pub fn get_snippet(&self, index_id: &str) -> Result<Option<SnippetRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT index_id, pack_id, language, framework, version, exact_version_seen,
                    kind, topic, symbol, description, helper, code,
                    error_tags_json, related_ids_json, updated_at
             FROM snippets WHERE index_id = ?1",
        )?;
        stmt.query_row(params![index_id], row_to_snippet_record)
            .optional()
            .with_context(|| format!("failed to fetch snippet '{index_id}'"))
    }

    /// Exact `build_fetch` lookup: returns the primary snippet plus up to
    /// `max_prerequisites` (default `2`) 1-hop `related_ids` prerequisite snippets.
    pub fn fetch_with_prerequisites(
        &self,
        index_id: &str,
        max_prerequisites: usize,
    ) -> Result<Option<BuildSnippet>> {
        let Some(primary) = self.get_snippet(index_id)? else {
            return Ok(None);
        };

        let mut prerequisites = Vec::new();
        let mut missing_related_ids = Vec::new();
        let mut seen = std::collections::HashSet::new();
        seen.insert(primary.index_id.clone());

        for rel_id in primary.related_ids.iter() {
            if prerequisites.len() >= max_prerequisites {
                break;
            }
            if !seen.insert(rel_id.clone()) {
                continue;
            }
            match self.get_snippet(rel_id)? {
                Some(prereq) => prerequisites.push(prereq),
                None => missing_related_ids.push(rel_id.clone()),
            }
        }

        Ok(Some(BuildSnippet {
            primary,
            prerequisites,
            missing_related_ids,
        }))
    }

    /// Insert a telemetry row into `rerank_logs` and return its row ID.
    pub fn log_rerank(&self, entry: &RerankLogEntry) -> Result<i64> {
        let candidate_ids_json = serde_json::to_string(&entry.candidate_ids)?;
        let selected_ids_json = serde_json::to_string(&entry.selected_ids)?;
        let checker_int: Option<i64> = entry.checker_passed.map(i64::from);
        let timestamp = Utc::now().to_rfc3339();

        self.conn
            .execute(
                "INSERT INTO rerank_logs (
                    pack_id, phase, query, candidate_ids_json, selected_ids_json,
                    checker_passed, timestamp
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    entry.pack_id,
                    entry.phase.as_str(),
                    entry.query,
                    candidate_ids_json,
                    selected_ids_json,
                    checker_int,
                    timestamp,
                ],
            )
            .context("failed to insert rerank_logs telemetry entry")?;

        Ok(self.conn.last_insert_rowid())
    }

    /// Update `checker_passed` on a previously logged `rerank_logs` row once the
    /// deterministic verifier completes.
    pub fn update_rerank_outcome(&self, log_id: i64, checker_passed: bool) -> Result<bool> {
        let affected = self
            .conn
            .execute(
                "UPDATE rerank_logs SET checker_passed = ?1 WHERE id = ?2",
                params![i64::from(checker_passed), log_id],
            )
            .with_context(|| format!("failed to update rerank_logs row {log_id}"))?;
        Ok(affected > 0)
    }

    /// List recent telemetry entries from `rerank_logs` (newest first).
    pub fn list_rerank_logs(
        &self,
        pack_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<RerankLogRecord>> {
        let mut logs = Vec::new();
        if let Some(pid) = pack_id {
            let trimmed = pid.trim();
            let lookup = if trimmed == "all" || trimmed.starts_with("multi:") {
                trimmed.to_owned()
            } else {
                normalize_pack_id(trimmed)
            };
            let mut stmt = self.conn.prepare(
                "SELECT id, pack_id, phase, query, candidate_ids_json, selected_ids_json,
                        checker_passed, timestamp
                 FROM rerank_logs
                 WHERE pack_id = ?1
                 ORDER BY id DESC
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![lookup, limit as i64], row_to_rerank_log)?;
            for row in rows {
                logs.push(row?);
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT id, pack_id, phase, query, candidate_ids_json, selected_ids_json,
                        checker_passed, timestamp
                 FROM rerank_logs
                 ORDER BY id DESC
                 LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit as i64], row_to_rerank_log)?;
            for row in rows {
                logs.push(row?);
            }
        }
        Ok(logs)
    }
}

fn row_to_pack_metadata(row: &rusqlite::Row<'_>) -> rusqlite::Result<PackMetadata> {
    let count: i64 = row.get(4)?;
    Ok(PackMetadata {
        pack_id: row.get(0)?,
        language: row.get(1)?,
        framework: row.get(2)?,
        version: row.get(3)?,
        record_count: usize::try_from(count).unwrap_or(0),
        source_path: row.get(5)?,
        indexed_at: row.get(6)?,
    })
}

fn row_to_snippet_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<SnippetRecord> {
    let kind_str: String = row.get(6)?;
    let kind = kind_str.parse::<RecordKind>().map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(
            6,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                err.to_string(),
            )),
        )
    })?;

    let error_tags_json: String = row.get(12)?;
    let related_ids_json: String = row.get(13)?;

    let error_tags: Vec<String> = serde_json::from_str(&error_tags_json).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(12, rusqlite::types::Type::Text, Box::new(err))
    })?;
    let related_ids: Vec<String> = serde_json::from_str(&related_ids_json).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(13, rusqlite::types::Type::Text, Box::new(err))
    })?;

    Ok(SnippetRecord {
        index_id: row.get(0)?,
        pack_id: row.get(1)?,
        language: row.get(2)?,
        framework: row.get(3)?,
        version: row.get(4)?,
        exact_version_seen: row.get(5)?,
        kind,
        topic: row.get(7)?,
        symbol: row.get(8)?,
        description: row.get(9)?,
        helper: row.get(10)?,
        code: row.get(11)?,
        error_tags,
        related_ids,
        updated_at: row.get(14)?,
    })
}

fn row_to_rerank_log(row: &rusqlite::Row<'_>) -> rusqlite::Result<RerankLogRecord> {
    let phase_str: String = row.get(2)?;
    let phase = phase_str.parse::<SearchPhase>().map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(
            2,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                err.to_string(),
            )),
        )
    })?;

    let cand_json: String = row.get(4)?;
    let sel_json: String = row.get(5)?;
    let candidate_ids: Vec<String> = serde_json::from_str(&cand_json).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, Box::new(err))
    })?;
    let selected_ids: Vec<String> = serde_json::from_str(&sel_json).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, Box::new(err))
    })?;
    let checker_int: Option<i64> = row.get(6)?;

    Ok(RerankLogRecord {
        id: row.get(0)?,
        pack_id: row.get(1)?,
        phase,
        query: row.get(3)?,
        candidate_ids,
        selected_ids,
        checker_passed: checker_int.map(|v| v != 0),
        timestamp: row.get(7)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_record(id: &str, symbol: &str, related: Vec<&str>) -> SnippetRecord {
        SnippetRecord {
            index_id: id.to_owned(),
            pack_id: "python_pydantic_2_14".to_owned(),
            language: "python".to_owned(),
            framework: "pydantic".to_owned(),
            version: "2.14".to_owned(),
            exact_version_seen: Some("2.14.4".to_owned()),
            kind: RecordKind::Recipe,
            topic: "validators".to_owned(),
            symbol: symbol.to_owned(),
            description: format!("Description for {symbol}"),
            helper: format!("Helper for {symbol}"),
            code: format!("# code for {symbol}"),
            error_tags: vec!["ValidationError".to_owned()],
            related_ids: related.into_iter().map(str::to_owned).collect(),
            updated_at: Some("2026-12-01".to_owned()),
        }
    }

    #[test]
    fn stores_packs_fetches_snippet_with_capped_one_hop_prerequisites_and_logs_reranks() {
        let mut db = SearchDb::open_in_memory().unwrap();
        let meta = PackMetadata {
            pack_id: "python_pydantic_2_14".to_owned(),
            language: "python".to_owned(),
            framework: "pydantic".to_owned(),
            version: "2.14".to_owned(),
            record_count: 4,
            source_path: Some("data/packs/python/pydantic_2_14.jsonl".to_owned()),
            indexed_at: Utc::now().to_rfc3339(),
        };

        // Primary points to 3 related_ids (plus itself and a duplicate); build_fetch must cap at 2 1-hop prereqs.
        let records = vec![
            sample_record(
                "pydantic:2.14:model_validator:01",
                "model_validator",
                vec![
                    "pydantic:2.14:base_model:01",
                    "pydantic:2.14:field:01",
                    "pydantic:2.14:config_dict:01",
                ],
            ),
            sample_record(
                "pydantic:2.14:base_model:01",
                "BaseModel",
                vec!["pydantic:2.14:config_dict:01"], // 2nd-hop must NOT be pulled
            ),
            sample_record("pydantic:2.14:field:01", "Field", vec![]),
            sample_record("pydantic:2.14:config_dict:01", "ConfigDict", vec![]),
        ];

        let inserted = db.upsert_pack(&meta, &records).unwrap();
        assert_eq!(inserted, 4);
        assert_eq!(db.list_packs().unwrap().len(), 1);
        assert_eq!(
            db.get_pack("python_pydantic_2_14")
                .unwrap()
                .unwrap()
                .record_count,
            4
        );

        let fetched = db
            .fetch_with_prerequisites("pydantic:2.14:model_validator:01", DEFAULT_MAX_PREREQUISITES)
            .unwrap()
            .unwrap();
        assert_eq!(fetched.primary.symbol, "model_validator");
        assert_eq!(fetched.prerequisites.len(), 2);
        assert_eq!(fetched.prerequisites[0].index_id, "pydantic:2.14:base_model:01");
        assert_eq!(fetched.prerequisites[1].index_id, "pydantic:2.14:field:01");
        assert!(fetched.missing_related_ids.is_empty());

        // Telemetry logging + outcome update.
        let log_id = db
            .log_rerank(&RerankLogEntry {
                pack_id: "python_pydantic_2_14".to_owned(),
                phase: SearchPhase::Repair,
                query: "ValidationError model_validator".to_owned(),
                candidate_ids: vec![
                    "pydantic:2.14:model_validator:01".to_owned(),
                    "pydantic:2.14:field:01".to_owned(),
                ],
                selected_ids: vec!["pydantic:2.14:model_validator:01".to_owned()],
                checker_passed: None,
            })
            .unwrap();
        assert!(db.update_rerank_outcome(log_id, true).unwrap());

        let logs = db
            .list_rerank_logs(Some("python_pydantic_2_14"), 10)
            .unwrap();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].phase, SearchPhase::Repair);
        assert_eq!(logs[0].checker_passed, Some(true));
        assert!(!logs[0].timestamp.is_empty());
    }
}
