# `sisu_search`

`sisu_search` is the language- and framework-agnostic knowledge indexing, retrieval, and reranking engine of **sisu**.  
It combines a generic one-record-per-snippet JSONL schema, **SQLite (`rusqlite`)** for pack metadata, $O(1)$ snippet/prerequisite fetches, and `rerank_logs` telemetry, **Tantivy (`0.27.0`)** with a custom code-aware tokenizer (`code_tok`), and a pluggable `Reranker` (`LexicalSymbolReranker`) powering three distinct retrieval modes (`plan_lookup`, `build_fetch`, `repair_lookup`).

---

## Module Overview

| File | Responsibility | Key Types / Functions |
| :--- | :--- | :--- |
| `mod.rs` | Unified `SisuSearchEngine` combining SQLite, Tantivy, and `Reranker` across all 3 query modes, plus `.tar.zst` shard compilation from JSONL. | `SisuSearchEngine`, `PlanLookupResult`, `BuildFetchResult`, `RepairLookupResult`, `build_shard_archive_from_jsonl` |
| `schema.rs` | Generic JSONL record schema, validation/normalization, query result types, and streaming JSONL loader. | `SnippetRecord`, `RecordKind` (`Symbol \| Recipe \| Gotcha`), `PackMetadata`, `PlanHit`, `BuildSnippet`, `RepairHit`, `SearchFilter`, `load_jsonl_file`, `parse_jsonl_str` |
| `tokenizer.rs` | Custom Tantivy `code_tok` tokenizer preserving full identifiers while splitting `snake_case`, `camelCase`, `PascalCase`, and acronym boundaries into sub-tokens. | `CODE_TOKENIZER_NAME`, `CodeTokenizer`, `CodeTokenStream`, `tokenize_code_terms` |
| `db.rs` | SQLite (`rusqlite`) persistence for `packs`, $O(1)$ `snippets` & 1-hop `related_ids` lookups, and `rerank_logs` telemetry. | `SearchDb`, `SearchPhase`, `RerankLogEntry`, `RerankLogRecord`, `DEFAULT_MAX_PREREQUISITES` |
| `tantivy_idx.rs` | Tantivy (`0.27.0`) schema builder, `code_tok` registration, pack indexing, and phase-boosted BM25 retrieval. | `TantivySnippetIndex`, `SnippetIndexFields`, `build_snippet_schema` |
| `reranker.rs` | Pluggable `Reranker` trait and deterministic `LexicalSymbolReranker` (ready to swap for trained classification rerankers later). | `Reranker`, `LexicalSymbolReranker`, `LexicalRerankerWeights`, `SearchCandidate`, `RankedCandidate` |

---

## Generic JSONL Record Schema (`schema.rs`)

Each line in a pack file (e.g. `data/packs/<language>/<framework>_<version>.jsonl`) represents one snippet record:

```json
{
  "index_id": "pydantic:2.14:model_validator_after:01",
  "pack_id": "python_pydantic_2_14",
  "language": "python",
  "framework": "pydantic",
  "version": "2.14",
  "kind": "recipe",
  "topic": "validators",
  "symbol": "model_validator",
  "description": "Runs cross-field validation after individual fields are parsed and typed.",
  "helper": "Use @model_validator(mode='after') when validating relationships between multiple fields.",
  "code": "from pydantic import BaseModel, model_validator\n...",
  "error_tags": ["ValidationError", "v1_root_validator"],
  "related_ids": ["pydantic:2.14:base_model:01"]
}
```

Notes:
- `kind` must be one of `"symbol"`, `"recipe"`, or `"gotcha"`.
- `version` is normalized to `major.minor` (e.g. `"2.14.4"` → `"2.14"`).
- `pack_id` is canonicalized via `normalize_pack_id` to `<language>_<framework>_<version_underscored>` (e.g. `"python:pydantic:2.14"` or `"python/pydantic/2.14.4"` → `"python_pydantic_2_14"`), keeping JSONL, `pack_meta.json`, `.tar.zst` filenames, SQLite rows, and `SearchFilter` scopes aligned without silent mismatches.
- `SearchFilter::for_packs(...)` supports deterministic multi-dependency scoping (normalizing, deduplicating, and sorting pack IDs into an exact multi-pack Tantivy `OR` clause).
- `description` also accepts `"one_liner"` or `"desc"` JSON aliases on read.

---

## SQLite Storage (`db.rs`)

`SearchDb` creates three tables (persistent at e.g. `.sisu/sisu.db` with WAL mode or in-memory for tests):

1. **`packs`**: `pack_id` (PK), `language`, `framework`, `version`, `record_count`, `source_path`, `indexed_at`.
2. **`snippets`**: `index_id` (PK for $O(1)$ lookups), `pack_id` (FK with `ON DELETE CASCADE`), `language`, `framework`, `version`, `exact_version_seen`, `kind`, `topic`, `symbol`, `description`, `helper`, `code`, `error_tags_json`, `related_ids_json`, `updated_at`.
3. **`rerank_logs`**: `id`, `pack_id`, `phase` (`plan | build | repair`), `query`, `candidate_ids_json`, `selected_ids_json`, `checker_passed` (`NULL | 0 | 1`), `timestamp` (RFC 3339).

Once deterministic verification completes, callers invoke `record_checker_outcome(log_id, passed)` so every retrieval decision is labeled for training future rerankers.

---

## Tantivy `0.27.0` Index & `code_tok` Tokenizer (`tokenizer.rs`, `tantivy_idx.rs`)

### `code_tok` Tokenization
- Extracts `[A-Za-z0-9_]+` identifiers across punctuation (`.`, `::`, `(`, `)`, etc.).
- Preserves the full lowercased identifier (`position_length = sub_tokens.len()`) **and** emits split `snake_case`, `camelCase`, `PascalCase`, and acronym-boundary sub-tokens at consecutive positions:
  - `model_validator` → `["model_validator", "model", "validator"]`
  - `ValidationError` → `["validationerror", "validation", "error"]`
  - `HTTPResponseParser` → `["httpresponseparser", "http", "response", "parser"]`
- Single-word identifiers (e.g. `router`, `E0382`) emit once without duplicates.

### Tantivy Field Layout
- Exact untokenized filter/key fields (`STRING | STORED`): `index_id`, `pack_id`, `language`, `framework`, `version`, `kind`.
- Code-tokenized searchable fields (`TEXT(code_tok) | STORED`): `topic`, `symbol`, `description`, `helper`, `code`, `error_tags` (multi-valued).

---

## Query Modes & Reranking (`reranker.rs`, `mod.rs`)

| Mode | Method | Scoring / Boosts | Returned Payload |
| :--- | :--- | :--- | :--- |
| **1. Plan** | `plan_lookup(query, filter, top_k)` | High weights on `symbol` (`3.5`), `description` (`2.5`), `helper` (`2.0`), `topic` (`1.5`); low `code` weight (`0.2`). Reranked via `LexicalSymbolReranker` for exact symbol & metadata overlap. | Lightweight `PlanHit` metadata **only** (`index_id`, `symbol`, `desc`, `helper`, `kind`, `score`) — never returns `code`. |
| **2. Build** | `build_fetch(index_id)` | Exact $O(1)$ primary-key SQLite lookup. | Full `SnippetRecord` (`primary`) + up to **2** 1-hop `related_ids` prerequisite snippets (`prerequisites`) + `missing_related_ids`. |
| **3. Repair** | `repair_lookup(query, filter, top_k)` | High weights on `error_tags` (`4.5`) and `symbol` (`3.0`), lenient stderr query parsing, Tantivy `gotcha` boost (`1.75`), plus `LexicalSymbolReranker` error-tag & `gotcha` bonuses (`+2.0`). | Full `RepairHit` (`index_id`, `symbol`, `kind`, `desc`, `helper`, `code`, `error_tags`, `related_ids`, `score`). |

---

## Usage Example

```rust
use std::path::Path;
use sisu::sisu_search::{SearchFilter, SisuSearchEngine};

let mut engine = SisuSearchEngine::open(
    Path::new(".sisu/sisu.db"),
    Path::new(".sisu/shards/python_pydantic_2_14"),
)?;

// Ingest any language/framework JSONL pack
engine.ingest_jsonl_file(Path::new("data/packs/python/pydantic_2_14.jsonl"))?;

let filter = SearchFilter::for_pack("python_pydantic_2_14");

// 1. Plan phase (metadata only)
let plan = engine.plan_lookup("cross field model_validator", &filter, 3)?;

// 2. Build phase (exact snippet + up to 2 1-hop prerequisites)
if let Some(hit) = plan.hits.first() {
    let built = engine.build_fetch(&hit.index_id)?;
    let _ = built;
}

// 3. Repair phase (stderr -> error_tags + gotcha boost)
let repair = engine.repair_lookup("PydanticUserError: root_validator removed", &filter, 2)?;
engine.record_checker_outcome(repair.log_id, true)?;
```

---

## Building `.tar.zst` Shards, SQLite Hydration & Running Tests

Compile any JSONL pack into a `.tar.zst` shard (containing the compiled Tantivy index, `pack_meta.json`, and canonical `snippets.jsonl`) consumable by `sisu_specs::shards`:
```rust
use std::path::Path;
use sisu::sisu_search::{SisuSearchEngine, build_shard_archive_from_jsonl};

build_shard_archive_from_jsonl(
    Path::new("data/packs/python/pydantic_2_14.jsonl"),
    Path::new("~/.sisu/shards/python_pydantic_2_14.tar.zst"),
)?;

// Unpacking or opening a fresh SQLite DB hydrates full SnippetRecord rows automatically:
let engine = SisuSearchEngine::open_workspace(Path::new("/path/to/project"))?;
```
Both `SisuSearchEngine::open(fresh_db, unpacked_shard_dir)` and `SisuSearchEngine::open_workspace(project_dir)` automatically hydrate full `SnippetRecord` rows (`description`, `helper`, `code`, `error_tags`, `related_ids`) into SQLite from embedded `snippets.jsonl` (falling back to stored Tantivy fields for legacy archives), so `plan_lookup`, `build_fetch`, and `repair_lookup` work immediately without manual pre-seeding.

Run tests from the repository root:
```bash
cargo test --manifest-path crates/Cargo.toml sisu_search
```
Tests verify JSONL validation/normalization, canonical pack ID & multi-pack filtering, `code_tok` `snake_case`/`camelCase`/acronym splitting and Tantivy token stream positions, SQLite `packs` + $O(1)$ `snippets` + 2-prerequisite 1-hop capping + `rerank_logs`, `LexicalSymbolReranker` phase boosts (including multi-tag diagnostic stacking), all 3 query modes end-to-end, and `.tar.zst` shard unpack + fresh SQLite hydration round-trips.
