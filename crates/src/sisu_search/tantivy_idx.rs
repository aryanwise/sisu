use std::path::Path;

use anyhow::{Context, Result};
use tantivy::collector::TopDocs;
use tantivy::directory::MmapDirectory;
use tantivy::query::{BooleanQuery, BoostQuery, Occur, Query, TermQuery};
use tantivy::schema::{
    Field, IndexRecordOption, STORED, STRING, Schema, TextFieldIndexing, TextOptions, Value,
};
use tantivy::{DocAddress, Index, IndexReader, IndexWriter, ReloadPolicy, TantivyDocument, Term};

use crate::sisu_search::schema::{
    RecordKind, SearchFilter, SnippetRecord, normalize_pack_id, normalize_version_string,
};
use crate::sisu_search::tokenizer::{
    CODE_TOKENIZER_NAME, CodeTokenizer, tokenize_weighted_query_terms,
};

const WRITER_HEAP_BYTES: usize = 15_000_000;

/// Schema field handles for the generic Sisu Tantivy knowledge index.
#[derive(Debug, Clone, Copy)]
pub struct SnippetIndexFields {
    pub index_id: Field,
    pub pack_id: Field,
    pub language: Field,
    pub framework: Field,
    pub version: Field,
    pub kind: Field,
    pub topic: Field,
    pub symbol: Field,
    pub description: Field,
    pub helper: Field,
    pub code: Field,
    pub error_tags: Field,
    pub related_ids: Option<Field>,
    pub exact_version_seen: Option<Field>,
    pub updated_at: Option<Field>,
}

impl SnippetIndexFields {
    fn from_schema(schema: &Schema) -> Result<Self> {
        let req = |name: &str| -> Result<Field> {
            schema
                .get_field(name)
                .with_context(|| format!("Tantivy shard schema missing required field '{name}'"))
        };
        Ok(Self {
            index_id: req("index_id")?,
            pack_id: req("pack_id")?,
            language: req("language")?,
            framework: req("framework")?,
            version: req("version")?,
            kind: req("kind")?,
            topic: req("topic")?,
            symbol: req("symbol")?,
            description: req("description")?,
            helper: req("helper")?,
            code: req("code")?,
            error_tags: req("error_tags")?,
            related_ids: schema.get_field("related_ids").ok(),
            exact_version_seen: schema.get_field("exact_version_seen").ok(),
            updated_at: schema.get_field("updated_at").ok(),
        })
    }
}

/// Build the generic Tantivy (`0.27.0`) schema using `STRING | STORED` for exact
/// filter/key fields and `code_tok` `TEXT | STORED` for searchable code & docs fields.
pub fn build_snippet_schema() -> (Schema, SnippetIndexFields) {
    let mut builder = Schema::builder();

    let code_text_options = TextOptions::default()
        .set_indexing_options(
            TextFieldIndexing::default()
                .set_tokenizer(CODE_TOKENIZER_NAME)
                .set_index_option(IndexRecordOption::WithFreqsAndPositions),
        )
        .set_stored();

    let index_id = builder.add_text_field("index_id", STRING | STORED);
    let pack_id = builder.add_text_field("pack_id", STRING | STORED);
    let language = builder.add_text_field("language", STRING | STORED);
    let framework = builder.add_text_field("framework", STRING | STORED);
    let version = builder.add_text_field("version", STRING | STORED);
    let kind = builder.add_text_field("kind", STRING | STORED);

    let topic = builder.add_text_field("topic", code_text_options.clone());
    let symbol = builder.add_text_field("symbol", code_text_options.clone());
    let description = builder.add_text_field("description", code_text_options.clone());
    let helper = builder.add_text_field("helper", code_text_options.clone());
    let code = builder.add_text_field("code", code_text_options.clone());
    let error_tags = builder.add_text_field("error_tags", code_text_options);

    let related_ids = builder.add_text_field("related_ids", STORED);
    let exact_version_seen = builder.add_text_field("exact_version_seen", STORED);
    let updated_at = builder.add_text_field("updated_at", STORED);

    let schema = builder.build();
    let fields = SnippetIndexFields {
        index_id,
        pack_id,
        language,
        framework,
        version,
        kind,
        topic,
        symbol,
        description,
        helper,
        code,
        error_tags,
        related_ids: Some(related_ids),
        exact_version_seen: Some(exact_version_seen),
        updated_at: Some(updated_at),
    };
    (schema, fields)
}

/// Tantivy (`0.27.0`) BM25 index registered with `code_tok` supporting multi-mode
/// Plan and Repair candidate retrieval across any language/framework pack.
pub struct TantivySnippetIndex {
    index: Index,
    reader: IndexReader,
    fields: SnippetIndexFields,
}

impl TantivySnippetIndex {
    /// Open an existing Tantivy index at `dir` or create a new one if absent.
    pub fn open_or_create(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("failed to create Tantivy index dir {}", dir.display()))?;
        let (schema, _) = build_snippet_schema();
        let mmap = MmapDirectory::open(dir)
            .with_context(|| format!("failed to open Tantivy directory {}", dir.display()))?;
        let index = Index::open_or_create(mmap, schema)
            .with_context(|| format!("failed to open or create Tantivy index in {}", dir.display()))?;
        let fields = SnippetIndexFields::from_schema(&index.schema())?;
        Self::from_index(index, fields)
    }

    /// Create an isolated in-memory Tantivy index (for fast unit/integration tests).
    pub fn in_memory() -> Result<Self> {
        let (schema, fields) = build_snippet_schema();
        let index = Index::create_in_ram(schema);
        Self::from_index(index, fields)
    }

    fn from_index(index: Index, fields: SnippetIndexFields) -> Result<Self> {
        index
            .tokenizers()
            .register(CODE_TOKENIZER_NAME, CodeTokenizer);
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()
            .context("failed to build Tantivy IndexReader")?;
        Ok(Self {
            index,
            reader,
            fields,
        })
    }

    /// Total number of live indexed documents across all packs.
    pub fn total_docs(&self) -> u64 {
        self.reader.searcher().num_docs()
    }

    /// Number of live indexed documents matching canonical `pack_id`.
    pub fn count_pack_docs(&self, pack_id: &str) -> Result<u64> {
        let canonical = normalize_pack_id(pack_id);
        let term = Term::from_field_text(self.fields.pack_id, &canonical);
        let searcher = self.reader.searcher();
        let count = searcher
            .doc_freq(&term)
            .context("failed to query Tantivy pack document frequency")?;
        Ok(count)
    }

    /// Export all live stored documents as validated, normalized [`SnippetRecord`]s.
    /// Used as a backwards-compatible fallback when hydrating SQLite from shard
    /// archives that predate embedded `snippets.jsonl`.
    pub fn export_all_records(&self) -> Result<Vec<SnippetRecord>> {
        let searcher = self.reader.searcher();
        let mut records = Vec::new();

        for (seg_ord, segment_reader) in searcher.segment_readers().iter().enumerate() {
            for doc_id in 0..segment_reader.max_doc() {
                if segment_reader.is_deleted(doc_id) {
                    continue;
                }
                let doc: TantivyDocument = searcher
                    .doc(DocAddress::new(seg_ord as u32, doc_id))
                    .context("failed to read stored Tantivy document during hydration")?;

                let first_str = |field: Field| -> String {
                    doc.get_first(field)
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_owned()
                };

                let kind_str = first_str(self.fields.kind);
                let kind = kind_str.parse::<RecordKind>().with_context(|| {
                    format!("invalid stored record kind '{kind_str}' in Tantivy shard")
                })?;

                let error_tags: Vec<String> = doc
                    .get_all(self.fields.error_tags)
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect();
                let related_ids: Vec<String> = self
                    .fields
                    .related_ids
                    .map(|f| {
                        doc.get_all(f)
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                let exact_version_seen = self.fields.exact_version_seen.and_then(|f| {
                    doc.get_first(f)
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                });
                let updated_at = self.fields.updated_at.and_then(|f| {
                    doc.get_first(f)
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                });

                let mut rec = SnippetRecord {
                    index_id: first_str(self.fields.index_id),
                    pack_id: first_str(self.fields.pack_id),
                    language: first_str(self.fields.language),
                    framework: first_str(self.fields.framework),
                    version: first_str(self.fields.version),
                    exact_version_seen,
                    kind,
                    topic: first_str(self.fields.topic),
                    symbol: first_str(self.fields.symbol),
                    description: first_str(self.fields.description),
                    helper: first_str(self.fields.helper),
                    code: first_str(self.fields.code),
                    error_tags,
                    related_ids,
                    updated_at,
                };
                rec.normalize_and_validate()?;
                records.push(rec);
            }
        }

        records.sort_by(|a, b| a.index_id.cmp(&b.index_id));
        Ok(records)
    }

    /// Replace all indexed documents for `pack_id` with `records`, commit, and
    /// reload the reader immediately so new documents are searchable.
    pub fn upsert_pack(&mut self, pack_id: &str, records: &[SnippetRecord]) -> Result<usize> {
        let canonical = normalize_pack_id(pack_id);
        let effective_pack_id = if canonical.is_empty() {
            pack_id.trim().to_owned()
        } else {
            canonical
        };

        let mut writer: IndexWriter = self
            .index
            .writer(WRITER_HEAP_BYTES)
            .context("failed to create Tantivy IndexWriter")?;

        writer.delete_term(Term::from_field_text(
            self.fields.pack_id,
            &effective_pack_id,
        ));
        if pack_id != effective_pack_id {
            writer.delete_term(Term::from_field_text(self.fields.pack_id, pack_id));
        }

        for rec in records {
            let mut doc = TantivyDocument::new();
            doc.add_text(self.fields.index_id, &rec.index_id);
            doc.add_text(self.fields.pack_id, &effective_pack_id);
            doc.add_text(self.fields.language, &rec.language);
            doc.add_text(self.fields.framework, &rec.framework);
            doc.add_text(self.fields.version, &rec.version);
            doc.add_text(self.fields.kind, rec.kind.as_str());
            doc.add_text(self.fields.topic, &rec.topic);
            doc.add_text(self.fields.symbol, &rec.symbol);
            doc.add_text(self.fields.description, &rec.description);
            doc.add_text(self.fields.helper, &rec.helper);
            doc.add_text(self.fields.code, &rec.code);
            for tag in &rec.error_tags {
                doc.add_text(self.fields.error_tags, tag);
            }
            if let Some(rel_field) = self.fields.related_ids {
                for rel_id in &rec.related_ids {
                    doc.add_text(rel_field, rel_id);
                }
            }
            if let (Some(ver_field), Some(exact_ver)) =
                (self.fields.exact_version_seen, rec.exact_version_seen.as_deref())
            {
                doc.add_text(ver_field, exact_ver);
            }
            if let (Some(upd_field), Some(updated_at)) =
                (self.fields.updated_at, rec.updated_at.as_deref())
            {
                doc.add_text(upd_field, updated_at);
            }
            writer.add_document(doc)?;
        }

        writer.commit().context("failed to commit Tantivy index")?;
        self.reader
            .reload()
            .context("failed to reload Tantivy reader after commit")?;
        Ok(records.len())
    }

    /// Plan-mode BM25 candidate retrieval:
    /// heavily boosted on `symbol`, `description`, and `helper` with low `code` weight.
    /// Returns `(index_id, bm25_score)` pairs sorted by score descending.
    pub fn search_plan_candidates(
        &self,
        query_text: &str,
        filter: &SearchFilter,
        limit: usize,
    ) -> Result<Vec<(String, f32)>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let field_weights = [
            (self.fields.symbol, 3.5_f32),
            (self.fields.description, 2.5_f32),
            (self.fields.helper, 2.0_f32),
            (self.fields.topic, 1.5_f32),
            (self.fields.code, 0.2_f32),
        ];
        let Some(main_query) = build_multi_field_term_query(query_text, &field_weights) else {
            return Ok(Vec::new());
        };
        let final_query = self.apply_filter(main_query, filter, None);
        self.execute_top_ids(final_query.as_ref(), limit)
    }

    /// Repair-mode BM25 candidate retrieval:
    /// heavily boosted on `error_tags` and `symbol` with an explicit bonus for
    /// `gotcha` records. Tokenizes directly through `code_tok` so raw compiler
    /// and runtime `stderr` strings (colons, quotes, brackets, tracebacks) never
    /// fail query parsing.
    pub fn search_repair_candidates(
        &self,
        query_text: &str,
        filter: &SearchFilter,
        limit: usize,
    ) -> Result<Vec<(String, f32)>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let field_weights = [
            (self.fields.error_tags, 4.5_f32),
            (self.fields.symbol, 3.0_f32),
            (self.fields.description, 1.5_f32),
            (self.fields.helper, 1.2_f32),
            (self.fields.code, 0.8_f32),
        ];
        let Some(main_query) = build_multi_field_term_query(query_text, &field_weights) else {
            return Ok(Vec::new());
        };

        // Add an optional `Should` boost on `kind == "gotcha"` so matching gotchas
        // get elevated in Repair mode without pulling unrelated gotchas on their own.
        let gotcha_term = Term::from_field_text(self.fields.kind, RecordKind::Gotcha.as_str());
        let gotcha_boost: Box<dyn Query> = Box::new(BoostQuery::new(
            Box::new(TermQuery::new(gotcha_term, IndexRecordOption::Basic)),
            1.75,
        ));

        let final_query = self.apply_filter(main_query, filter, Some(gotcha_boost));
        self.execute_top_ids(final_query.as_ref(), limit)
    }

    fn apply_filter(
        &self,
        main_query: Box<dyn Query>,
        filter: &SearchFilter,
        optional_boost: Option<Box<dyn Query>>,
    ) -> Box<dyn Query> {
        let mut clauses: Vec<(Occur, Box<dyn Query>)> = vec![(Occur::Must, main_query)];

        let pack_ids = filter.effective_pack_ids();
        match pack_ids.len() {
            0 => {}
            1 => {
                clauses.push((
                    Occur::Must,
                    Box::new(TermQuery::new(
                        Term::from_field_text(self.fields.pack_id, &pack_ids[0]),
                        IndexRecordOption::Basic,
                    )),
                ));
            }
            _ => {
                let pack_clauses: Vec<(Occur, Box<dyn Query>)> = pack_ids
                    .iter()
                    .map(|pid| {
                        let q: Box<dyn Query> = Box::new(TermQuery::new(
                            Term::from_field_text(self.fields.pack_id, pid),
                            IndexRecordOption::Basic,
                        ));
                        (Occur::Should, q)
                    })
                    .collect();
                clauses.push((Occur::Must, Box::new(BooleanQuery::new(pack_clauses))));
            }
        }
        if let Some(language) = filter.language.as_deref() {
            clauses.push((
                Occur::Must,
                Box::new(TermQuery::new(
                    Term::from_field_text(
                        self.fields.language,
                        &language.trim().to_ascii_lowercase(),
                    ),
                    IndexRecordOption::Basic,
                )),
            ));
        }
        if let Some(framework) = filter.framework.as_deref() {
            clauses.push((
                Occur::Must,
                Box::new(TermQuery::new(
                    Term::from_field_text(
                        self.fields.framework,
                        &framework.trim().to_ascii_lowercase(),
                    ),
                    IndexRecordOption::Basic,
                )),
            ));
        }
        if let Some(version) = filter.version.as_deref() {
            let norm_ver = normalize_version_string(version);
            clauses.push((
                Occur::Must,
                Box::new(TermQuery::new(
                    Term::from_field_text(self.fields.version, &norm_ver),
                    IndexRecordOption::Basic,
                )),
            ));
        }
        if let Some(boost) = optional_boost {
            clauses.push((Occur::Should, boost));
        }

        if clauses.len() == 1 {
            clauses.remove(0).1
        } else {
            Box::new(BooleanQuery::new(clauses))
        }
    }

    fn execute_top_ids(&self, query: &dyn Query, limit: usize) -> Result<Vec<(String, f32)>> {
        let searcher = self.reader.searcher();
        let top_docs = searcher
            .search(query, &TopDocs::with_limit(limit).order_by_score())
            .context("Tantivy search execution failed")?;

        let mut results = Vec::with_capacity(top_docs.len());
        for (score, doc_addr) in top_docs {
            let doc: TantivyDocument = searcher
                .doc(doc_addr)
                .context("failed to load stored Tantivy document")?;
            if let Some(val) = doc.get_first(self.fields.index_id) {
                if let Some(id) = val.as_str() {
                    results.push((id.to_owned(), score));
                }
            }
        }
        Ok(results)
    }
}

/// Tokenize `query_text` through `code_tok` and build a multi-field boosted
/// [`BooleanQuery`] directly from unique terms. This avoids Lucene syntax
/// misinterpretation on raw stack traces, compiler codes (`error[E0382]:`),
/// Rust paths (`Router::route`), quotes, or slashes.
fn build_multi_field_term_query(
    query_text: &str,
    field_weights: &[(Field, f32)],
) -> Option<Box<dyn Query>> {
    let weighted_terms = tokenize_weighted_query_terms(query_text);
    if weighted_terms.is_empty() {
        return None;
    }

    let mut clauses: Vec<(Occur, Box<dyn Query>)> =
        Vec::with_capacity(weighted_terms.len() * field_weights.len());
    for (term_text, term_weight) in &weighted_terms {
        for &(field, field_weight) in field_weights {
            let tq: Box<dyn Query> = Box::new(TermQuery::new(
                Term::from_field_text(field, term_text),
                IndexRecordOption::WithFreqs,
            ));
            clauses.push((
                Occur::Should,
                Box::new(BoostQuery::new(tq, field_weight * term_weight)),
            ));
        }
    }

    Some(Box::new(BooleanQuery::new(clauses)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_rec(
        id: &str,
        kind: RecordKind,
        symbol: &str,
        desc: &str,
        helper: &str,
        code: &str,
        error_tags: Vec<&str>,
    ) -> SnippetRecord {
        SnippetRecord {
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
            helper: helper.to_owned(),
            code: code.to_owned(),
            error_tags: error_tags.into_iter().map(str::to_owned).collect(),
            related_ids: Vec::new(),
            updated_at: None,
        }
    }

    #[test]
    fn code_tok_matches_snake_case_camel_case_and_plan_vs_repair_boosts() {
        let mut idx = TantivySnippetIndex::in_memory().unwrap();
        let records = vec![
            mk_rec(
                "pydantic:2.14:model_validator:01",
                RecordKind::Recipe,
                "model_validator",
                "Cross-field validation after individual fields parse.",
                "Use @model_validator(mode='after') for date ranges.",
                "from pydantic import BaseModel, model_validator",
                vec!["ValidationError"],
            ),
            mk_rec(
                "pydantic:2.14:code_mention_only:01",
                RecordKind::Recipe,
                "TypeAdapter",
                "Validate standalone non-BaseModel types.",
                "Use for raw lists or TypedDict.",
                "# example mentioning model_validator model_validator validator inside code",
                vec![],
            ),
            mk_rec(
                "pydantic:2.14:root_validator_gotcha:01",
                RecordKind::Gotcha,
                "model_validator",
                "v1 @root_validator was removed in Pydantic v2; use @model_validator.",
                "Replace @root_validator with @model_validator(mode='after').",
                "@model_validator(mode='after')\ndef check(self): return self",
                vec!["PydanticUserError", "root_validator", "v1_root_validator"],
            ),
        ];

        idx.upsert_pack("python_pydantic_2_14", &records).unwrap();

        // Sub-token query ("validator") and exact query ("model_validator") both hit.
        let plan_hits = idx
            .search_plan_candidates("model_validator cross field", &SearchFilter::default(), 5)
            .unwrap();
        assert!(!plan_hits.is_empty());
        assert_eq!(plan_hits[0].0, "pydantic:2.14:model_validator:01");

        // camelCase sub-token match: "type adapter" matches `TypeAdapter`.
        let camel_hits = idx
            .search_plan_candidates("adapter", &SearchFilter::default(), 5)
            .unwrap();
        assert_eq!(camel_hits[0].0, "pydantic:2.14:code_mention_only:01");

        // Repair mode on raw traceback stderr ranks the matching gotcha first.
        let repair_hits = idx
            .search_repair_candidates(
                "pydantic.errors.PydanticUserError: `root_validator` is deprecated/removed",
                &SearchFilter::for_pack("python_pydantic_2_14"),
                5,
            )
            .unwrap();
        assert!(!repair_hits.is_empty());
        assert_eq!(repair_hits[0].0, "pydantic:2.14:root_validator_gotcha:01");
    }
}
