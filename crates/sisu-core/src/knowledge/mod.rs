//! Surgical knowledge extractor: slices only the enclosing AST scope + file imports via
//! `crate::repair::tree_sitter`, and sniffs exact API signatures, type definitions, and docs
//! from local installed packages (`~/.cargo/registry/src/`, `.venv`, `node_modules`) and project files.

pub mod slicer;
pub mod sniffer;

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::repair::tree_sitter::SliceError;
use crate::runner::Diagnostic;

pub use slicer::{CodeContext, extract_code_context};
pub use sniffer::{SnifferPaths, SymbolKnowledge, sniff_symbols};

/// Errors produced during surgical code slicing or file access.
#[derive(Debug, Error)]
pub enum KnowledgeError {
    #[error("Failed to read source file {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("Tree-sitter slicing failed: {0}")]
    Slice(#[from] SliceError),
}

/// Complete surgical knowledge bundle assembled for one failing diagnostic.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractedKnowledge {
    pub code_context: CodeContext,
    pub symbols: Vec<SymbolKnowledge>,
}

/// High-level extractor wiring Tree-sitter slicing and local package sniffing.
#[derive(Debug, Clone, Default)]
pub struct KnowledgeExtractor {
    pub paths: SnifferPaths,
}

impl KnowledgeExtractor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_paths(paths: SnifferPaths) -> Self {
        Self { paths }
    }

    /// Extracts the enclosing code slice + imports around `diagnostic` and sniffs
    /// local signatures/docs for failing symbols.
    pub fn extract(
        &self,
        workspace: &Path,
        diagnostic: &Diagnostic,
    ) -> Result<ExtractedKnowledge, KnowledgeError> {
        let code_context = extract_code_context(workspace, diagnostic)?;
        let symbols = sniff_symbols(workspace, diagnostic, &code_context.imports, &self.paths);
        Ok(ExtractedKnowledge {
            code_context,
            symbols,
        })
    }
}
