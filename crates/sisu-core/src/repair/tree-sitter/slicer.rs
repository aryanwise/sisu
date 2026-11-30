use std::{ops::Range, path::Path};

use thiserror::Error;
use tree_sitter::{Node, Tree};

use super::languages::{Language, LanguageError};

const CONTEXT_LINES: usize = 15;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SliceKind {
    EnclosingScope,
    LineWindow,
}

/// A view into the source snapshot. Lines are 1-based and inclusive.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CodeSlice<'a> {
    pub text: &'a str,
    pub start_line: usize,
    pub end_line: usize,
    /// Half-open UTF-8 byte offsets into the original source.
    pub byte_range: Range<usize>,
    pub kind: SliceKind,
}

#[derive(Debug, Error)]
pub enum SliceError {
    #[error(transparent)]
    Language(#[from] LanguageError),
    #[error("Tree-sitter did not produce a syntax tree")]
    ParseFailed,
    #[error("line {line} is outside the source (1..={line_count})")]
    InvalidLine { line: usize, line_count: usize },
    #[error("byte column {column} is outside line {line} or splits a UTF-8 character")]
    InvalidColumn { line: usize, column: usize },
}

/// Finds the smallest supported scope around the first non-whitespace byte on a line.
pub fn slice_at_line(
    path: impl AsRef<Path>,
    source: &str,
    error_line: usize,
) -> Result<CodeSlice<'_>, SliceError> {
    slice(path.as_ref(), source, error_line, None)
}

/// Selects a scope using a 1-based line and UTF-8 byte column.
pub fn slice_at_position(
    path: impl AsRef<Path>,
    source: &str,
    error_line: usize,
    byte_column: usize,
) -> Result<CodeSlice<'_>, SliceError> {
    slice(path.as_ref(), source, error_line, Some(byte_column))
}

/// Returns direct file-level import statements in source order.
pub fn extract_imports(path: impl AsRef<Path>, source: &str) -> Result<Vec<&str>, SliceError> {
    let language = Language::from_path(path)?;
    let tree = parse(language, source)?;
    let root = tree.root_node();
    let mut cursor = root.walk();
    Ok(root
        .named_children(&mut cursor)
        .filter(|node| {
            matches!(
                (language, node.kind()),
                (Language::Rust, "use_declaration")
                    | (
                        Language::Python,
                        "import_statement" | "import_from_statement" | "future_import_statement"
                    )
                    | (
                        Language::JavaScript | Language::TypeScript | Language::Tsx | Language::Css,
                        "import_statement"
                    )
                    | (Language::TypeScript | Language::Tsx, "import_alias")
            )
        })
        .map(|node| &source[node.byte_range()])
        .collect())
}

fn slice<'a>(
    path: &Path,
    source: &'a str,
    error_line: usize,
    byte_column: Option<usize>,
) -> Result<CodeSlice<'a>, SliceError> {
    let language = Language::from_path(path)?;
    let mut line_starts = vec![0];
    line_starts.extend(
        source
            .match_indices('\n')
            .map(|(byte, _)| byte + 1)
            .filter(|&start| start < source.len()),
    );
    let line_count = line_starts.len();
    if !(1..=line_count).contains(&error_line) {
        return Err(SliceError::InvalidLine {
            line: error_line,
            line_count,
        });
    }

    let line_start = line_starts[error_line - 1];
    let line_end = line_starts.get(error_line).copied().unwrap_or(source.len());
    let line = source[line_start..line_end].trim_end_matches(['\r', '\n']);
    let anchor = line_start
        + match byte_column {
            Some(column) if column > 0 && line.is_char_boundary(column - 1) => column - 1,
            Some(column) => {
                return Err(SliceError::InvalidColumn {
                    line: error_line,
                    column,
                });
            }
            None if line.trim_start().is_empty() => 0,
            None => line.len() - line.trim_start().len(),
        };

    let tree = parse(language, source)?;
    let mut node = tree.root_node().descendant_for_byte_range(anchor, anchor);
    while let Some(current) = node {
        if let Some(scope) = scope_for_node(language, current) {
            let byte_range = scope.byte_range();
            let end = scope.end_position();
            return Ok(CodeSlice {
                text: &source[byte_range.clone()],
                start_line: scope.start_position().row + 1,
                end_line: end.row + usize::from(end.column > 0),
                byte_range,
                kind: SliceKind::EnclosingScope,
            });
        }
        node = current.parent();
    }

    let start_line = error_line.saturating_sub(CONTEXT_LINES).max(1);
    let end_line = error_line.saturating_add(CONTEXT_LINES).min(line_count);
    let end = line_starts.get(end_line).copied().unwrap_or(source.len());
    let byte_range = line_starts[start_line - 1]..end;
    Ok(CodeSlice {
        text: &source[byte_range.clone()],
        start_line,
        end_line,
        byte_range,
        kind: SliceKind::LineWindow,
    })
}

fn parse(language: Language, source: &str) -> Result<Tree, SliceError> {
    language
        .parser()?
        .parse(source, None)
        .ok_or(SliceError::ParseFailed)
}

fn scope_for_node(language: Language, node: Node<'_>) -> Option<Node<'_>> {
    match language {
        Language::Rust => matches!(
            node.kind(),
            "function_item" | "function_signature_item" | "struct_item"
        )
        .then_some(node),
        Language::Python => match node.kind() {
            "class_definition" | "function_definition" => Some(
                node.parent()
                    .filter(|parent| parent.kind() == "decorated_definition")
                    .unwrap_or(node),
            ),
            "decorated_definition" => Some(node),
            _ => None,
        },
        Language::JavaScript | Language::TypeScript | Language::Tsx => javascript_scope(node),
        Language::Html | Language::Css | Language::Json => None,
    }
}

fn javascript_scope(node: Node<'_>) -> Option<Node<'_>> {
    if node.kind() == "export_statement" {
        let declaration = node
            .child_by_field_name("declaration")
            .or_else(|| node.child_by_field_name("value"))?;
        return (is_javascript_scope(declaration) || single_function_binding(declaration))
            .then_some(node);
    }

    let scope = if is_javascript_scope(node) {
        node.parent()
            .filter(|parent| {
                is_javascript_binding(*parent) && parent.child_by_field_name("value") == Some(node)
            })
            .unwrap_or(node)
    } else if is_javascript_binding(node) || single_function_binding(node) {
        node
    } else {
        return None;
    };

    // Keep a declaration's keyword and export wrapper when there are no sibling bindings.
    let scope = scope
        .parent()
        .filter(|parent| single_function_binding(*parent))
        .unwrap_or(scope);
    Some(
        scope
            .parent()
            .filter(|parent| parent.kind() == "export_statement")
            .unwrap_or(scope),
    )
}

fn is_javascript_scope(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "function_declaration"
            | "function_expression"
            | "function_signature"
            | "generator_function_declaration"
            | "generator_function"
            | "arrow_function"
            | "method_definition"
            | "method_signature"
            | "abstract_method_signature"
            | "class"
            | "class_declaration"
            | "abstract_class_declaration"
    )
}

fn is_javascript_binding(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "variable_declarator" | "field_definition" | "public_field_definition" | "pair"
    ) && node
        .child_by_field_name("value")
        .is_some_and(is_javascript_scope)
}

fn single_function_binding(node: Node<'_>) -> bool {
    if !matches!(node.kind(), "lexical_declaration" | "variable_declaration") {
        return false;
    }
    let mut cursor = node.walk();
    let mut children = node
        .named_children(&mut cursor)
        .filter(|child| !child.is_extra() || child.is_error());
    children.next().is_some_and(is_javascript_binding) && children.next().is_none()
}
