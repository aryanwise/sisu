use std::path::{Path, PathBuf};

use thiserror::Error;
use tree_sitter::Parser;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Language {
    Rust,
    Python,
    TypeScript,
    Tsx,
    JavaScript,
    Html,
    Css,
    Json,
}

#[derive(Debug, Error)]
pub enum LanguageError {
    #[error("no Tree-sitter grammar for {0:?}")]
    UnsupportedPath(PathBuf),
    #[error("could not initialize the Tree-sitter grammar: {0}")]
    Grammar(#[from] tree_sitter::LanguageError),
}

impl Language {
    pub fn from_path(path: impl AsRef<Path>) -> Result<Self, LanguageError> {
        let path = path.as_ref();
        let extension = path
            .extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_lowercase);

        match extension.as_deref() {
            Some("rs") => Ok(Self::Rust),
            Some("py" | "pyi" | "pyw") => Ok(Self::Python),
            Some("ts" | "mts" | "cts") => Ok(Self::TypeScript),
            Some("tsx") => Ok(Self::Tsx),
            Some("js" | "jsx" | "mjs" | "cjs") => Ok(Self::JavaScript),
            Some("html" | "htm") => Ok(Self::Html),
            Some("css") => Ok(Self::Css),
            Some("json") => Ok(Self::Json),
            _ => Err(LanguageError::UnsupportedPath(path.to_owned())),
        }
    }

    pub fn parser(self) -> Result<Parser, LanguageError> {
        let grammar = match self {
            Self::Rust => tree_sitter_rust::LANGUAGE,
            Self::Python => tree_sitter_python::LANGUAGE,
            Self::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT,
            Self::Tsx => tree_sitter_typescript::LANGUAGE_TSX,
            Self::JavaScript => tree_sitter_javascript::LANGUAGE,
            Self::Html => tree_sitter_html::LANGUAGE,
            Self::Css => tree_sitter_css::LANGUAGE,
            Self::Json => tree_sitter_json::LANGUAGE,
        };

        let mut parser = Parser::new();
        parser.set_language(&grammar.into())?;
        Ok(parser)
    }
}

/// Initializes a parser using the file extension.
pub fn parser_for_path(path: impl AsRef<Path>) -> Result<Parser, LanguageError> {
    Language::from_path(path)?.parser()
}
