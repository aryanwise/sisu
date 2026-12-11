use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;

use tree_sitter::{Node, Parser, Tree, TreeCursor};

/// Languages backed by feature-gated `tree-sitter` grammars in Sisu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AstLanguage {
    Python,
    TypeScript,
    Tsx,
    Rust,
}

/// Errors raised when resolving a feature-gated Tree-sitter parser for a file extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AstParserError {
    UnsupportedExtension(String),
    FeatureDisabled(&'static str),
    GrammarLoad(String),
}

impl fmt::Display for AstParserError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedExtension(ext) => {
                write!(f, "no tree-sitter parser registered for extension '.{ext}'")
            }
            Self::FeatureDisabled(feat) => {
                write!(f, "tree-sitter grammar feature '{feat}' is disabled")
            }
            Self::GrammarLoad(msg) => write!(f, "failed to load tree-sitter grammar: {msg}"),
        }
    }
}

impl std::error::Error for AstParserError {}

/// Map a file extension (case-insensitive) to a supported [`AstLanguage`].
pub fn language_for_extension(ext: &str) -> Result<AstLanguage, AstParserError> {
    match ext.trim().trim_start_matches('.').to_ascii_lowercase().as_str() {
        "py" | "pyi" => Ok(AstLanguage::Python),
        "ts" | "mts" | "cts" | "js" | "mjs" | "cjs" => Ok(AstLanguage::TypeScript),
        "tsx" | "jsx" => Ok(AstLanguage::Tsx),
        "rs" => Ok(AstLanguage::Rust),
        other => Err(AstParserError::UnsupportedExtension(other.to_owned())),
    }
}

/// Construct a feature-gated `tree_sitter::Parser` for the given file extension.
pub fn get_parser_for_extension(ext: &str) -> Result<(AstLanguage, Parser), AstParserError> {
    let lang = language_for_extension(ext)?;
    let mut parser = Parser::new();
    match lang {
        AstLanguage::Python => {
            #[cfg(feature = "ts-python")]
            {
                parser
                    .set_language(&tree_sitter_python::LANGUAGE.into())
                    .map_err(|e| AstParserError::GrammarLoad(e.to_string()))?;
            }
            #[cfg(not(feature = "ts-python"))]
            {
                return Err(AstParserError::FeatureDisabled("ts-python"));
            }
        }
        AstLanguage::TypeScript => {
            #[cfg(feature = "ts-typescript")]
            {
                parser
                    .set_language(&tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into())
                    .map_err(|e| AstParserError::GrammarLoad(e.to_string()))?;
            }
            #[cfg(not(feature = "ts-typescript"))]
            {
                return Err(AstParserError::FeatureDisabled("ts-typescript"));
            }
        }
        AstLanguage::Tsx => {
            #[cfg(feature = "ts-typescript")]
            {
                parser
                    .set_language(&tree_sitter_typescript::LANGUAGE_TSX.into())
                    .map_err(|e| AstParserError::GrammarLoad(e.to_string()))?;
            }
            #[cfg(not(feature = "ts-typescript"))]
            {
                return Err(AstParserError::FeatureDisabled("ts-typescript"));
            }
        }
        AstLanguage::Rust => {
            #[cfg(feature = "ts-rust")]
            {
                parser
                    .set_language(&tree_sitter_rust::LANGUAGE.into())
                    .map_err(|e| AstParserError::GrammarLoad(e.to_string()))?;
            }
            #[cfg(not(feature = "ts-rust"))]
            {
                return Err(AstParserError::FeatureDisabled("ts-rust"));
            }
        }
    }
    Ok((lang, parser))
}

/// Parse source text for `path` using the feature-gated grammar matching its extension.
pub fn parse_source(path: &Path, source: &str) -> Result<(AstLanguage, Tree), AstParserError> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .ok_or_else(|| AstParserError::UnsupportedExtension(String::new()))?;
    let (lang, mut parser) = get_parser_for_extension(ext)?;
    let tree = parser
        .parse(source, None)
        .ok_or_else(|| AstParserError::GrammarLoad("tree-sitter returned no syntax tree".to_owned()))?;
    Ok((lang, tree))
}

/// A concrete syntax error discovered by Tree-sitter (`ERROR` or `is_missing()` node).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxErrorSite {
    pub line: usize,
    pub column: usize,
    pub is_missing: bool,
    pub snippet: String,
}

/// Result of running a fast Tree-sitter syntax pre-check before verification commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxCheckResult {
    pub supported: bool,
    pub has_error: bool,
    pub errors: Vec<SyntaxErrorSite>,
}

/// Check `source` for syntax errors using Tree-sitter (`root_node().has_error()`).
/// Unsupported file extensions gracefully return `supported: false, has_error: false`.
pub fn check_syntax(path: &Path, source: &str) -> SyntaxCheckResult {
    let Ok((_, tree)) = parse_source(path, source) else {
        return SyntaxCheckResult {
            supported: false,
            has_error: false,
            errors: Vec::new(),
        };
    };

    let root = tree.root_node();
    if !root.has_error() {
        return SyntaxCheckResult {
            supported: true,
            has_error: false,
            errors: Vec::new(),
        };
    }

    let mut errors = Vec::new();
    collect_syntax_errors(tree.walk(), source.as_bytes(), &mut errors, 12);
    if errors.is_empty() {
        errors.push(SyntaxErrorSite {
            line: 1,
            column: 1,
            is_missing: false,
            snippet: "syntax error detected in AST".to_owned(),
        });
    }

    SyntaxCheckResult {
        supported: true,
        has_error: true,
        errors,
    }
}

fn collect_syntax_errors(
    mut cursor: TreeCursor<'_>,
    bytes: &[u8],
    out: &mut Vec<SyntaxErrorSite>,
    limit: usize,
) {
    if out.len() >= limit {
        return;
    }
    let node = cursor.node();
    if node.is_error() || node.is_missing() {
        let pos = node.start_position();
        let raw = node.utf8_text(bytes).unwrap_or("").trim();
        let snippet = truncate_chars(
            if raw.is_empty() { node.kind() } else { raw },
            80,
        );
        out.push(SyntaxErrorSite {
            line: pos.row + 1,
            column: pos.column + 1,
            is_missing: node.is_missing(),
            snippet,
        });
        // Avoid duplicating nested children of an ERROR block.
        return;
    }

    if node.has_error() && cursor.goto_first_child() {
        loop {
            collect_syntax_errors(cursor.clone(), bytes, out, limit);
            if out.len() >= limit || !cursor.goto_next_sibling() {
                break;
            }
        }
    }
}

/// Discovered symbol metadata extracted via Tree-sitter for `checker/` and `build/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectedSymbol {
    /// Simple symbol name (e.g. `"validate_range"` or `"DateRange"`).
    pub name: String,
    /// Optional container-qualified name (e.g. `"DateRange.validate_range"` or `"Router::route"`).
    pub qualified_name: Option<String>,
    /// AST kind (e.g. `"function_definition"`, `"class_definition"`, `"function_item"`).
    pub kind: String,
    /// 1-based start line.
    pub line: usize,
    /// Compact first-line signature preview.
    pub signature: String,
    /// `true` if the body is empty or a trivial stub (`pass`, `...`, `todo!()`, `unimplemented!()`, etc.).
    pub is_stub: bool,
    /// Human-readable reason when `is_stub == true`.
    pub stub_reason: Option<String>,
}

/// Inspect all declared symbols in `source` using Tree-sitter `TreeCursor` traversal,
/// detecting empty/stub bodies for Python, TypeScript/TSX, and Rust.
pub fn inspect_file_symbols(path: &Path, source: &str) -> Result<Vec<InspectedSymbol>, AstParserError> {
    let (lang, tree) = parse_source(path, source)?;
    let mut symbols = Vec::new();
    walk_symbols(
        tree.walk(),
        lang,
        source.as_bytes(),
        None,
        &mut symbols,
    );
    Ok(symbols)
}

/// Inspect all imported symbol identifiers in `source` (Python `import` / `from ... import`,
/// Rust `use ...`, TypeScript `import ...`) so `plan/` and `checker/` can cleanly
/// distinguish imported external symbols from locally declared symbols.
pub fn inspect_imported_symbols(
    path: &Path,
    source: &str,
) -> Result<Vec<String>, AstParserError> {
    let (lang, tree) = parse_source(path, source)?;
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    collect_imported_symbol_names(tree.root_node(), lang, source.as_bytes(), &mut seen, &mut out);
    Ok(out)
}

fn collect_imported_symbol_names(
    root: Node<'_>,
    lang: AstLanguage,
    bytes: &[u8],
    seen: &mut BTreeSet<String>,
    out: &mut Vec<String>,
) {
    let mut push_name = |raw: &str| {
        let cleaned = raw.trim();
        if !cleaned.is_empty()
            && !matches!(cleaned, "*" | "self" | "super" | "crate" | "as" | "from" | "import")
            && seen.insert(cleaned.to_owned())
        {
            out.push(cleaned.to_owned());
        }
    };

    let mut cursor = root.walk();
    if !cursor.goto_first_child() {
        return;
    }

    loop {
        let child = cursor.node();
        match lang {
            AstLanguage::Python => match child.kind() {
                "import_from_statement" => {
                    // `from pkg.sub import A, B as C` -> collect imported `name` children only
                    // (excluding `module_name`).
                    let mut inner = child.walk();
                    if inner.goto_first_child() {
                        let mut past_import_kw = false;
                        loop {
                            let n = inner.node();
                            if n.kind() == "import" {
                                past_import_kw = true;
                            } else if past_import_kw && n.is_named() {
                                extract_python_import_target(n, bytes, &mut push_name);
                            }
                            if !inner.goto_next_sibling() {
                                break;
                            }
                        }
                    }
                }
                "import_statement" => {
                    let mut inner = child.walk();
                    if inner.goto_first_child() {
                        loop {
                            let n = inner.node();
                            if n.is_named() {
                                extract_python_import_target(n, bytes, &mut push_name);
                            }
                            if !inner.goto_next_sibling() {
                                break;
                            }
                        }
                    }
                }
                _ => {}
            },
            AstLanguage::Rust => {
                if child.kind() == "use_declaration" {
                    extract_rust_use_leaf_names(child, bytes, &mut push_name);
                }
            }
            AstLanguage::TypeScript | AstLanguage::Tsx => {
                if child.kind() == "import_statement" {
                    extract_ts_import_names(child, bytes, &mut push_name);
                }
            }
        }
        if !cursor.goto_next_sibling() {
            break;
        }
    }
}

fn extract_python_import_target(node: Node<'_>, bytes: &[u8], push: &mut impl FnMut(&str)) {
    match node.kind() {
        "aliased_import" => {
            if let Some(orig) = node.child_by_field_name("name") {
                if let Ok(txt) = orig.utf8_text(bytes) {
                    push(txt.rsplit('.').next().unwrap_or(txt));
                }
            }
            if let Some(alias) = node.child_by_field_name("alias") {
                if let Ok(txt) = alias.utf8_text(bytes) {
                    push(txt);
                }
            }
        }
        "dotted_name" | "identifier" => {
            if let Ok(txt) = node.utf8_text(bytes) {
                push(txt.rsplit('.').next().unwrap_or(txt));
            }
        }
        _ => {}
    }
}

fn extract_rust_use_leaf_names(node: Node<'_>, bytes: &[u8], push: &mut impl FnMut(&str)) {
    match node.kind() {
        "use_as_clause" => {
            if let Some(alias) = node.child_by_field_name("alias") {
                if let Ok(txt) = alias.utf8_text(bytes) {
                    push(txt);
                }
            }
            if let Some(path) = node.child_by_field_name("path") {
                if let Ok(txt) = path.utf8_text(bytes) {
                    push(txt.rsplit("::").next().unwrap_or(txt));
                }
            }
        }
        "scoped_identifier" => {
            if let Some(name) = node.child_by_field_name("name") {
                if let Ok(txt) = name.utf8_text(bytes) {
                    push(txt);
                }
            }
        }
        "identifier" => {
            if let Ok(txt) = node.utf8_text(bytes) {
                push(txt);
            }
        }
        _ => {
            let mut cursor = node.walk();
            if cursor.goto_first_child() {
                loop {
                    let c = cursor.node();
                    if c.is_named() {
                        // Inside `scoped_use_list`, skip the `path` prefix and descend only into `list`.
                        if node.kind() == "scoped_use_list"
                            && node.child_by_field_name("path").is_some_and(|p| p.id() == c.id())
                        {
                            // skip module prefix path
                        } else {
                            extract_rust_use_leaf_names(c, bytes, push);
                        }
                    }
                    if !cursor.goto_next_sibling() {
                        break;
                    }
                }
            }
        }
    }
}

fn extract_ts_import_names(node: Node<'_>, bytes: &[u8], push: &mut impl FnMut(&str)) {
    match node.kind() {
        "import_specifier" => {
            if let Some(name) = node.child_by_field_name("name") {
                if let Ok(txt) = name.utf8_text(bytes) {
                    push(txt);
                }
            }
            if let Some(alias) = node.child_by_field_name("alias") {
                if let Ok(txt) = alias.utf8_text(bytes) {
                    push(txt);
                }
            }
        }
        "namespace_import" => {
            let mut cursor = node.walk();
            if cursor.goto_first_child() {
                loop {
                    let c = cursor.node();
                    if c.kind() == "identifier" {
                        if let Ok(txt) = c.utf8_text(bytes) {
                            push(txt);
                        }
                    }
                    if !cursor.goto_next_sibling() {
                        break;
                    }
                }
            }
        }
        "identifier" => {
            if node
                .parent()
                .is_some_and(|p| p.kind() == "import_clause")
            {
                if let Ok(txt) = node.utf8_text(bytes) {
                    push(txt);
                }
            }
        }
        _ => {
            let mut cursor = node.walk();
            if cursor.goto_first_child() {
                loop {
                    let c = cursor.node();
                    if c.is_named() && c.kind() != "string" {
                        extract_ts_import_names(c, bytes, push);
                    }
                    if !cursor.goto_next_sibling() {
                        break;
                    }
                }
            }
        }
    }
}

/// Verify that `expected_symbol` exists in `symbols` with a non-stub implementation.
/// Matches either exact `name` or exact `qualified_name` (also supporting `::` vs `.`
/// container notation).
pub fn find_symbol_match<'a>(
    symbols: &'a [InspectedSymbol],
    expected_symbol: &str,
) -> Option<&'a InspectedSymbol> {
    let target = expected_symbol.trim();
    let target_dot = target.replace("::", ".");

    // Prefer a non-stub match if multiple symbols share a name (e.g. trait decl + impl method).
    let mut stub_fallback: Option<&InspectedSymbol> = None;
    for sym in symbols {
        let matches = sym.name == target
            || sym
                .qualified_name
                .as_deref()
                .is_some_and(|q| q == target || q.replace("::", ".") == target_dot);
        if matches {
            if !sym.is_stub {
                return Some(sym);
            }
            if stub_fallback.is_none() {
                stub_fallback = Some(sym);
            }
        }
    }
    stub_fallback
}

/// Build a concise verified on-disk symbol summary for `files` inside `project_dir`,
/// passed forward between milestones so downstream prompts rely on real code rather
/// than unverified model claims.
pub fn summarize_workspace_symbols(project_dir: &Path, rel_files: &[String]) -> String {
    let mut lines = Vec::new();
    for rel in rel_files {
        let full = project_dir.join(rel);
        let Ok(content) = std::fs::read_to_string(&full) else {
            continue;
        };
        match inspect_file_symbols(&full, &content) {
            Ok(syms) if !syms.is_empty() => {
                lines.push(format!("- {rel}:"));
                for sym in syms.iter().take(25) {
                    let label = sym
                        .qualified_name
                        .as_deref()
                        .unwrap_or(sym.name.as_str());
                    let stub_note = if sym.is_stub { " [STUB]" } else { "" };
                    lines.push(format!(
                        "    L{}: {} ({}){stub_note}",
                        sym.line, sym.signature, label
                    ));
                }
            }
            _ => {
                lines.push(format!("- {rel} ({} bytes)", content.len()));
            }
        }
    }
    if lines.is_empty() {
        "(no verified source files yet)".to_owned()
    } else {
        lines.join("\n")
    }
}

fn walk_symbols(
    mut cursor: TreeCursor<'_>,
    lang: AstLanguage,
    bytes: &[u8],
    container: Option<&str>,
    out: &mut Vec<InspectedSymbol>,
) {
    let node = cursor.node();
    let mut next_container: Option<String> = container.map(str::to_owned);

    match lang {
        AstLanguage::Python => match node.kind() {
            "class_definition" => {
                if let Some(name) = child_text_by_field(node, "name", bytes) {
                    let (is_stub, stub_reason) = check_python_body_stub(node, bytes);
                    let qualified_name = container.map(|c| format!("{c}.{name}"));
                    out.push(InspectedSymbol {
                        name: name.clone(),
                        qualified_name,
                        kind: node.kind().to_owned(),
                        line: node.start_position().row + 1,
                        signature: first_line_signature(node, bytes),
                        is_stub,
                        stub_reason,
                    });
                    next_container = Some(name);
                }
            }
            "function_definition" => {
                if let Some(name) = child_text_by_field(node, "name", bytes) {
                    let (is_stub, stub_reason) = check_python_body_stub(node, bytes);
                    let qualified_name = container.map(|c| format!("{c}.{name}"));
                    out.push(InspectedSymbol {
                        name,
                        qualified_name,
                        kind: node.kind().to_owned(),
                        line: node.start_position().row + 1,
                        signature: first_line_signature(node, bytes),
                        is_stub,
                        stub_reason,
                    });
                }
            }
            _ => {}
        },
        AstLanguage::Rust => match node.kind() {
            "struct_item" | "enum_item" | "trait_item" | "type_item" | "const_item"
            | "static_item" => {
                if let Some(name) = child_text_by_field(node, "name", bytes) {
                    let qualified_name = container.map(|c| format!("{c}::{name}"));
                    out.push(InspectedSymbol {
                        name: name.clone(),
                        qualified_name,
                        kind: node.kind().to_owned(),
                        line: node.start_position().row + 1,
                        signature: first_line_signature(node, bytes),
                        is_stub: false,
                        stub_reason: None,
                    });
                    if matches!(node.kind(), "trait_item") {
                        next_container = Some(name);
                    }
                }
            }
            "impl_item" => {
                if let Some(ty) = child_text_by_field(node, "type", bytes) {
                    let clean_ty = ty.split('<').next().unwrap_or(&ty).trim().to_owned();
                    next_container = Some(clean_ty);
                }
            }
            "function_item" => {
                if let Some(name) = child_text_by_field(node, "name", bytes) {
                    let (is_stub, stub_reason) = check_rust_body_stub(node, bytes);
                    let qualified_name = container.map(|c| format!("{c}::{name}"));
                    out.push(InspectedSymbol {
                        name,
                        qualified_name,
                        kind: node.kind().to_owned(),
                        line: node.start_position().row + 1,
                        signature: first_line_signature(node, bytes),
                        is_stub,
                        stub_reason,
                    });
                }
            }
            _ => {}
        },
        AstLanguage::TypeScript | AstLanguage::Tsx => match node.kind() {
            "class_declaration" | "abstract_class_declaration" => {
                if let Some(name) = child_text_by_field(node, "name", bytes) {
                    let (is_stub, stub_reason) = check_ts_class_stub(node, bytes);
                    let qualified_name = container.map(|c| format!("{c}.{name}"));
                    out.push(InspectedSymbol {
                        name: name.clone(),
                        qualified_name,
                        kind: node.kind().to_owned(),
                        line: node.start_position().row + 1,
                        signature: first_line_signature(node, bytes),
                        is_stub,
                        stub_reason,
                    });
                    next_container = Some(name);
                }
            }
            "interface_declaration" | "type_alias_declaration" | "enum_declaration" => {
                if let Some(name) = child_text_by_field(node, "name", bytes) {
                    out.push(InspectedSymbol {
                        name,
                        qualified_name: container.map(|c| c.to_owned()),
                        kind: node.kind().to_owned(),
                        line: node.start_position().row + 1,
                        signature: first_line_signature(node, bytes),
                        is_stub: false,
                        stub_reason: None,
                    });
                }
            }
            "function_declaration" | "method_definition" => {
                if let Some(name) = child_text_by_field(node, "name", bytes) {
                    let (is_stub, stub_reason) = check_ts_function_stub(node, bytes);
                    let qualified_name = container.map(|c| format!("{c}.{name}"));
                    out.push(InspectedSymbol {
                        name,
                        qualified_name,
                        kind: node.kind().to_owned(),
                        line: node.start_position().row + 1,
                        signature: first_line_signature(node, bytes),
                        is_stub,
                        stub_reason,
                    });
                }
            }
            "variable_declarator" => {
                if let (Some(name), Some(val)) = (
                    child_text_by_field(node, "name", bytes),
                    node.child_by_field_name("value"),
                ) {
                    if matches!(val.kind(), "arrow_function" | "function_expression") {
                        let (is_stub, stub_reason) = check_ts_function_stub(val, bytes);
                        let qualified_name = container.map(|c| format!("{c}.{name}"));
                        out.push(InspectedSymbol {
                            name,
                            qualified_name,
                            kind: "arrow_function".to_owned(),
                            line: node.start_position().row + 1,
                            signature: first_line_signature(node, bytes),
                            is_stub,
                            stub_reason,
                        });
                    }
                }
            }
            _ => {}
        },
    }

    if cursor.goto_first_child() {
        loop {
            walk_symbols(
                cursor.clone(),
                lang,
                bytes,
                next_container.as_deref(),
                out,
            );
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }
}

fn check_python_body_stub(node: Node<'_>, bytes: &[u8]) -> (bool, Option<String>) {
    let Some(body) = node.child_by_field_name("body") else {
        return (true, Some("missing body block".to_owned()));
    };

    let mut meaningful = Vec::new();
    let mut c = body.walk();
    if c.goto_first_child() {
        loop {
            let child = c.node();
            if child.is_named() && child.kind() != "comment" {
                // Skip leading docstring expression_statement containing only a string literal.
                let is_docstring = meaningful.is_empty()
                    && child.kind() == "expression_statement"
                    && child.named_child_count() == 1
                    && child
                        .named_child(0)
                        .is_some_and(|n| n.kind() == "string");
                if !is_docstring {
                    meaningful.push(child);
                }
            }
            if !c.goto_next_sibling() {
                break;
            }
        }
    }

    if meaningful.is_empty() {
        return (true, Some("empty Python body (or docstring only)".to_owned()));
    }

    if meaningful.len() == 1 {
        let only = meaningful[0];
        let text = only.utf8_text(bytes).unwrap_or("").trim();
        if only.kind() == "pass_statement" || text == "pass" {
            return (true, Some("stub body containing only 'pass'".to_owned()));
        }
        if only.kind() == "expression_statement" {
            if only
                .named_child(0)
                .is_some_and(|n| n.kind() == "ellipsis")
                || text == "..."
            {
                return (true, Some("stub body containing only '...'".to_owned()));
            }
        }
        if only.kind() == "raise_statement" && text.contains("NotImplementedError") {
            return (
                true,
                Some("stub body raising NotImplementedError".to_owned()),
            );
        }
    }

    (false, None)
}

fn check_rust_body_stub(node: Node<'_>, bytes: &[u8]) -> (bool, Option<String>) {
    let Some(body) = node.child_by_field_name("body") else {
        return (true, Some("missing Rust function body".to_owned()));
    };

    let mut meaningful = Vec::new();
    let mut c = body.walk();
    if c.goto_first_child() {
        loop {
            let child = c.node();
            if child.is_named() && !matches!(child.kind(), "line_comment" | "block_comment") {
                meaningful.push(child);
            }
            if !c.goto_next_sibling() {
                break;
            }
        }
    }

    if meaningful.is_empty() {
        return (true, Some("empty Rust function body '{}'".to_owned()));
    }

    if meaningful.len() == 1 {
        let text = meaningful[0].utf8_text(bytes).unwrap_or("").trim();
        let lower = text.to_ascii_lowercase();
        if lower.starts_with("todo!")
            || lower.starts_with("unimplemented!")
            || (lower.starts_with("panic!")
                && (lower.contains("todo") || lower.contains("not implemented")))
        {
            return (
                true,
                Some(format!(
                    "stub Rust body containing only '{}'",
                    truncate_chars(text, 40)
                )),
            );
        }
    }

    (false, None)
}

fn check_ts_class_stub(node: Node<'_>, bytes: &[u8]) -> (bool, Option<String>) {
    let Some(body) = node.child_by_field_name("body") else {
        return (true, Some("missing TypeScript class body".to_owned()));
    };
    let mut count = 0usize;
    let mut c = body.walk();
    if c.goto_first_child() {
        loop {
            let child = c.node();
            if child.is_named() && child.kind() != "comment" {
                let text = child.utf8_text(bytes).unwrap_or("").trim();
                if !text.is_empty() {
                    count += 1;
                }
            }
            if !c.goto_next_sibling() {
                break;
            }
        }
    }
    if count == 0 {
        (true, Some("empty TypeScript class body".to_owned()))
    } else {
        (false, None)
    }
}

fn check_ts_function_stub(node: Node<'_>, bytes: &[u8]) -> (bool, Option<String>) {
    let Some(body) = node.child_by_field_name("body") else {
        return (true, Some("missing TypeScript function body".to_owned()));
    };
    if body.kind() != "statement_block" {
        // Concise arrow expression body (e.g. `const add = (a, b) => a + b`).
        let text = body.utf8_text(bytes).unwrap_or("").trim();
        if text.is_empty() || text == "undefined" {
            return (true, Some("trivial stub arrow expression".to_owned()));
        }
        return (false, None);
    }

    let mut meaningful = Vec::new();
    let mut c = body.walk();
    if c.goto_first_child() {
        loop {
            let child = c.node();
            if child.is_named() && child.kind() != "comment" {
                meaningful.push(child);
            }
            if !c.goto_next_sibling() {
                break;
            }
        }
    }

    if meaningful.is_empty() {
        return (true, Some("empty TypeScript function body '{}'".to_owned()));
    }

    if meaningful.len() == 1 {
        let only = meaningful[0];
        let text = only.utf8_text(bytes).unwrap_or("").trim();
        let lower = text.to_ascii_lowercase();
        if only.kind() == "throw_statement"
            && (lower.contains("not implemented") || lower.contains("todo"))
        {
            return (
                true,
                Some(format!(
                    "stub TypeScript body throwing '{}'",
                    truncate_chars(text, 48)
                )),
            );
        }
    }

    (false, None)
}

/// Progressive AST scope escalation levels used by `repair/` across retries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscalationLevel {
    /// Attempt 1: Tight local slice around the failing AST node/line.
    LocalSlice = 1,
    /// Attempt 2: Enclosing function/method/block + signature, params/defaults, locals & imports.
    EnclosingScope = 2,
    /// Attempt 3+: Parent class/struct/`impl`/interface/module container + fields, validators & sibling methods.
    ParentContainer = 3,
}

impl EscalationLevel {
    pub fn for_attempt(attempt: u32) -> Self {
        match attempt {
            0 | 1 => Self::LocalSlice,
            2 => Self::EnclosingScope,
            _ => Self::ParentContainer,
        }
    }
}

impl fmt::Display for EscalationLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LocalSlice => write!(f, "Level 1 (tight local slice)"),
            Self::EnclosingScope => write!(f, "Level 2 (enclosing scope + params/locals)"),
            Self::ParentContainer => write!(f, "Level 3 (parent container + cross-scope context)"),
        }
    }
}

/// Structured AST slice + scope metadata extracted for a repair retry attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairAstSlice {
    pub level: EscalationLevel,
    pub used_ast: bool,
    pub start_line: usize,
    pub end_line: usize,
    pub code_slice: String,
    pub scope_signature: Option<String>,
    pub imports: Vec<String>,
    pub locals_and_params: Vec<String>,
    pub container_members: Vec<String>,
    /// Extracted symbols/type names used to widen `repair_lookup` and `related_ids` queries.
    pub extracted_symbols: Vec<String>,
}

/// Extract a size-bounded repair context slice around 1-based `error_line` using
/// progressive AST scope escalation, with graceful text-window fallback when a
/// file cannot be parsed or has an unsupported extension.
pub fn extract_repair_context(
    path: &Path,
    source: &str,
    error_line: usize,
    level: EscalationLevel,
    max_chars: usize,
) -> RepairAstSlice {
    let total_lines = source.lines().count().max(1);
    let clamped_line = error_line.clamp(1, total_lines);

    let Ok((lang, tree)) = parse_source(path, source) else {
        return text_window_fallback(source, clamped_line, level, max_chars);
    };

    let bytes = source.as_bytes();
    let root = tree.root_node();
    let target_row = clamped_line - 1;

    // Locate deepest AST node intersecting `target_row`.
    let Some(anchor) = find_node_at_line(root, target_row) else {
        return text_window_fallback(source, clamped_line, level, max_chars);
    };

    let imports = collect_imports(root, lang, bytes);

    match level {
        EscalationLevel::LocalSlice => {
            let local_node = ascend_to_statement(anchor, lang);
            let mut start_line = local_node.start_position().row + 1;
            let mut end_line = local_node.end_position().row + 1;
            // Ensure at least a small readable window if the statement is a single line.
            if end_line.saturating_sub(start_line) < 2 {
                start_line = start_line.saturating_sub(2).max(1);
                end_line = (end_line + 2).min(total_lines);
            }
            let raw_slice = format_numbered_lines(source, start_line, end_line);
            let extracted_symbols = collect_identifiers_in_node(local_node, bytes, 12);

            RepairAstSlice {
                level,
                used_ast: true,
                start_line,
                end_line,
                code_slice: truncate_chars(&raw_slice, max_chars),
                scope_signature: None,
                imports: Vec::new(),
                locals_and_params: Vec::new(),
                container_members: Vec::new(),
                extracted_symbols,
            }
        }
        EscalationLevel::EnclosingScope => {
            let scope_node = ascend_to_enclosing_scope(anchor, lang).unwrap_or(anchor);
            let start_line = scope_node.start_position().row + 1;
            let end_line = scope_node.end_position().row + 1;
            let scope_signature = Some(first_line_signature(scope_node, bytes));
            let locals_and_params = collect_params_and_locals(scope_node, lang, bytes);
            let extracted_symbols = collect_identifiers_in_node(scope_node, bytes, 20);
            let raw_slice = format_numbered_lines(source, start_line, end_line);

            RepairAstSlice {
                level,
                used_ast: true,
                start_line,
                end_line,
                code_slice: truncate_chars(&raw_slice, max_chars),
                scope_signature,
                imports,
                locals_and_params,
                container_members: Vec::new(),
                extracted_symbols,
            }
        }
        EscalationLevel::ParentContainer => {
            let scope_node = ascend_to_enclosing_scope(anchor, lang);
            let container_node = ascend_to_parent_container(anchor, lang).unwrap_or(root);
            let start_line = container_node.start_position().row + 1;
            let end_line = container_node.end_position().row + 1;
            let scope_signature = scope_node
                .map(|n| first_line_signature(n, bytes))
                .or_else(|| Some(first_line_signature(container_node, bytes)));
            let locals_and_params = scope_node
                .map(|n| collect_params_and_locals(n, lang, bytes))
                .unwrap_or_default();
            let container_members = collect_container_members(container_node, lang, bytes);
            let extracted_symbols = collect_identifiers_in_node(container_node, bytes, 30);
            let raw_slice = format_numbered_lines(source, start_line, end_line);

            RepairAstSlice {
                level,
                used_ast: true,
                start_line,
                end_line,
                code_slice: truncate_chars(&raw_slice, max_chars),
                scope_signature,
                imports,
                locals_and_params,
                container_members,
                extracted_symbols,
            }
        }
    }
}

fn text_window_fallback(
    source: &str,
    error_line: usize,
    level: EscalationLevel,
    max_chars: usize,
) -> RepairAstSlice {
    let total_lines = source.lines().count().max(1);
    let radius = match level {
        EscalationLevel::LocalSlice => 4,
        EscalationLevel::EnclosingScope => 15,
        EscalationLevel::ParentContainer => 40,
    };
    let start_line = error_line.saturating_sub(radius).max(1);
    let end_line = (error_line + radius).min(total_lines);
    let slice = format_numbered_lines(source, start_line, end_line);

    RepairAstSlice {
        level,
        used_ast: false,
        start_line,
        end_line,
        code_slice: truncate_chars(&slice, max_chars),
        scope_signature: None,
        imports: Vec::new(),
        locals_and_params: Vec::new(),
        container_members: Vec::new(),
        extracted_symbols: Vec::new(),
    }
}

fn find_node_at_line<'a>(root: Node<'a>, target_row: usize) -> Option<Node<'a>> {
    let mut best: Option<Node<'a>> = None;
    let mut cursor = root.walk();

    // Descend iteratively using TreeCursor to the deepest node spanning `target_row`.
    loop {
        let node = cursor.node();
        if node.start_position().row <= target_row && target_row <= node.end_position().row {
            best = Some(node);
            if cursor.goto_first_child() {
                continue;
            }
            break;
        }
        if !cursor.goto_next_sibling() {
            break;
        }
    }
    best
}

fn ascend_to_statement<'a>(mut node: Node<'a>, lang: AstLanguage) -> Node<'a> {
    let is_stmt = |kind: &str| match lang {
        AstLanguage::Python => kind.ends_with("_statement")
            || matches!(
                kind,
                "assignment" | "return_statement" | "raise_statement" | "assert_statement" | "if_statement" | "for_statement" | "with_statement"
            ),
        AstLanguage::Rust => matches!(
            kind,
            "let_declaration"
                | "expression_statement"
                | "return_expression"
                | "if_expression"
                | "match_expression"
                | "for_expression"
                | "field_declaration"
        ),
        AstLanguage::TypeScript | AstLanguage::Tsx => kind.ends_with("_statement")
            || matches!(
                kind,
                "lexical_declaration"
                    | "variable_declaration"
                    | "expression_statement"
                    | "return_statement"
                    | "public_field_definition"
            ),
    };

    while let Some(parent) = node.parent() {
        if is_stmt(node.kind()) {
            return node;
        }
        if is_enclosing_scope_kind(parent.kind(), lang) || parent.parent().is_none() {
            return node;
        }
        node = parent;
    }
    node
}

fn is_enclosing_scope_kind(kind: &str, lang: AstLanguage) -> bool {
    match lang {
        AstLanguage::Python => matches!(kind, "function_definition" | "decorated_definition"),
        AstLanguage::Rust => matches!(kind, "function_item" | "closure_expression"),
        AstLanguage::TypeScript | AstLanguage::Tsx => matches!(
            kind,
            "function_declaration" | "method_definition" | "arrow_function" | "function_expression"
        ),
    }
}

fn ascend_to_enclosing_scope<'a>(mut node: Node<'a>, lang: AstLanguage) -> Option<Node<'a>> {
    loop {
        if is_enclosing_scope_kind(node.kind(), lang) {
            // In Python, include decorators wrapping a function_definition when present.
            if lang == AstLanguage::Python
                && node.kind() == "function_definition"
                && node
                    .parent()
                    .is_some_and(|p| p.kind() == "decorated_definition")
            {
                return node.parent();
            }
            return Some(node);
        }
        node = node.parent()?;
    }
}

fn ascend_to_parent_container<'a>(mut node: Node<'a>, lang: AstLanguage) -> Option<Node<'a>> {
    let is_container = |kind: &str| match lang {
        AstLanguage::Python => matches!(kind, "class_definition"),
        AstLanguage::Rust => matches!(kind, "impl_item" | "struct_item" | "trait_item" | "mod_item"),
        AstLanguage::TypeScript | AstLanguage::Tsx => matches!(
            kind,
            "class_declaration" | "abstract_class_declaration" | "interface_declaration"
        ),
    };

    loop {
        if is_container(node.kind()) {
            if lang == AstLanguage::Python
                && node
                    .parent()
                    .is_some_and(|p| p.kind() == "decorated_definition")
            {
                return node.parent();
            }
            return Some(node);
        }
        node = node.parent()?;
    }
}

fn collect_imports(root: Node<'_>, lang: AstLanguage, bytes: &[u8]) -> Vec<String> {
    let mut imports = Vec::new();
    let mut cursor = root.walk();
    if cursor.goto_first_child() {
        loop {
            let child = cursor.node();
            let is_import = match lang {
                AstLanguage::Python => {
                    matches!(child.kind(), "import_statement" | "import_from_statement")
                }
                AstLanguage::Rust => matches!(child.kind(), "use_declaration"),
                AstLanguage::TypeScript | AstLanguage::Tsx => {
                    matches!(child.kind(), "import_statement")
                }
            };
            if is_import {
                if let Ok(text) = child.utf8_text(bytes) {
                    imports.push(truncate_chars(text.trim(), 140));
                }
            }
            if imports.len() >= 20 || !cursor.goto_next_sibling() {
                break;
            }
        }
    }
    imports
}

fn collect_params_and_locals(scope_node: Node<'_>, lang: AstLanguage, bytes: &[u8]) -> Vec<String> {
    let mut items = Vec::new();
    let mut seen = BTreeSet::new();
    let mut push_item = |s: String| {
        let cleaned = truncate_chars(s.trim(), 120);
        if !cleaned.is_empty() && seen.insert(cleaned.clone()) {
            items.push(cleaned);
        }
    };

    // Unwrap Python decorated_definition -> inner function_definition.
    let fn_node = if lang == AstLanguage::Python && scope_node.kind() == "decorated_definition" {
        scope_node
            .child_by_field_name("definition")
            .unwrap_or(scope_node)
    } else {
        scope_node
    };

    if let Some(params) = fn_node.child_by_field_name("parameters") {
        if let Ok(text) = params.utf8_text(bytes) {
            push_item(format!("params: {}", text.trim()));
        }
    }

    // Walk body for local declarations/assignments.
    if let Some(body) = fn_node.child_by_field_name("body") {
        collect_locals_recursive(body.walk(), lang, bytes, &mut push_item, 15);
    }

    items
}

fn collect_locals_recursive<F: FnMut(String)>(
    mut cursor: TreeCursor<'_>,
    lang: AstLanguage,
    bytes: &[u8],
    push: &mut F,
    remaining: usize,
) {
    if remaining == 0 {
        return;
    }
    let node = cursor.node();
    let is_local = match lang {
        AstLanguage::Python => matches!(node.kind(), "assignment"),
        AstLanguage::Rust => matches!(node.kind(), "let_declaration"),
        AstLanguage::TypeScript | AstLanguage::Tsx => {
            matches!(node.kind(), "lexical_declaration" | "variable_declaration")
        }
    };
    if is_local {
        if let Ok(text) = node.utf8_text(bytes) {
            let line = text.lines().next().unwrap_or("").trim();
            push(format!("local: {line}"));
        }
        return;
    }

    if cursor.goto_first_child() {
        let mut budget = remaining;
        loop {
            collect_locals_recursive(cursor.clone(), lang, bytes, push, budget);
            budget = budget.saturating_sub(1);
            if budget == 0 || !cursor.goto_next_sibling() {
                break;
            }
        }
    }
}

fn collect_container_members(
    container_node: Node<'_>,
    lang: AstLanguage,
    bytes: &[u8],
) -> Vec<String> {
    let mut members = Vec::new();
    let body = match lang {
        AstLanguage::Python => {
            let inner = if container_node.kind() == "decorated_definition" {
                container_node
                    .child_by_field_name("definition")
                    .unwrap_or(container_node)
            } else {
                container_node
            };
            inner.child_by_field_name("body").unwrap_or(inner)
        }
        AstLanguage::Rust => container_node
            .child_by_field_name("body")
            .unwrap_or(container_node),
        AstLanguage::TypeScript | AstLanguage::Tsx => container_node
            .child_by_field_name("body")
            .unwrap_or(container_node),
    };

    let mut cursor = body.walk();
    if cursor.goto_first_child() {
        loop {
            let child = cursor.node();
            if child.is_named() && !matches!(child.kind(), "comment" | "line_comment" | "block_comment") {
                let sig = first_line_signature(child, bytes);
                if !sig.is_empty() {
                    members.push(format!("L{}: {sig}", child.start_position().row + 1));
                }
            }
            if members.len() >= 25 || !cursor.goto_next_sibling() {
                break;
            }
        }
    }
    members
}

fn collect_identifiers_in_node(node: Node<'_>, bytes: &[u8], limit: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    collect_identifiers_recursive(node.walk(), bytes, &mut seen, &mut out, limit);
    out
}

fn collect_identifiers_recursive(
    mut cursor: TreeCursor<'_>,
    bytes: &[u8],
    seen: &mut BTreeSet<String>,
    out: &mut Vec<String>,
    limit: usize,
) {
    if out.len() >= limit {
        return;
    }
    let node = cursor.node();
    if matches!(
        node.kind(),
        "identifier"
            | "type_identifier"
            | "field_identifier"
            | "property_identifier"
            | "attribute"
    ) {
        if let Ok(text) = node.utf8_text(bytes) {
            let cleaned = text.trim();
            if cleaned.len() >= 2
                && !matches!(cleaned, "self" | "cls" | "this" | "None" | "true" | "false")
                && seen.insert(cleaned.to_owned())
            {
                out.push(cleaned.to_owned());
            }
        }
    }
    if cursor.goto_first_child() {
        loop {
            collect_identifiers_recursive(cursor.clone(), bytes, seen, out, limit);
            if out.len() >= limit || !cursor.goto_next_sibling() {
                break;
            }
        }
    }
}

fn child_text_by_field(node: Node<'_>, field: &str, bytes: &[u8]) -> Option<String> {
    let child = node.child_by_field_name(field)?;
    let text = child.utf8_text(bytes).ok()?.trim();
    if text.is_empty() {
        None
    } else {
        Some(text.to_owned())
    }
}

fn first_line_signature(node: Node<'_>, bytes: &[u8]) -> String {
    let text = node.utf8_text(bytes).unwrap_or("");
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.next().unwrap_or("");
    // Include decorator line + def line when node starts with `@`.
    if first.starts_with('@') || first.starts_with("#[") {
        if let Some(second) = lines.next() {
            return truncate_chars(&format!("{first} {second}"), 140);
        }
    }
    truncate_chars(first, 140)
}

fn format_numbered_lines(source: &str, start_line: usize, end_line: usize) -> String {
    source
        .lines()
        .enumerate()
        .skip(start_line.saturating_sub(1))
        .take(end_line.saturating_sub(start_line) + 1)
        .map(|(idx, line)| format!("{:>4} | {line}", idx + 1))
        .collect::<Vec<_>>()
        .join("\n")
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_owned()
    } else {
        let mut s: String = text.chars().take(max_chars).collect();
        s.push_str("...");
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_stubs_and_real_implementations_across_python_rust_and_typescript() {
        let py_src = r#"
class RangeModel:
    def stub_pass(self):
        """docstring only + pass"""
        pass

    def stub_ellipsis(self):
        ...

    def stub_not_impl(self):
        raise NotImplementedError("later")

    def real_check(self, start: int, end: int) -> bool:
        return end >= start
"#;
        let py_syms = inspect_file_symbols(Path::new("models.py"), py_src).unwrap();
        assert!(find_symbol_match(&py_syms, "stub_pass").unwrap().is_stub);
        assert!(find_symbol_match(&py_syms, "stub_ellipsis").unwrap().is_stub);
        assert!(find_symbol_match(&py_syms, "stub_not_impl").unwrap().is_stub);
        assert!(!find_symbol_match(&py_syms, "real_check").unwrap().is_stub);
        assert!(!find_symbol_match(&py_syms, "RangeModel.real_check").unwrap().is_stub);

        let rs_src = r#"
pub struct Calculator { pub bias: i32 }
impl Calculator {
    pub fn stub_todo(&self) -> i32 { todo!() }
    pub fn stub_unimpl(&self) -> i32 { unimplemented!() }
    pub fn stub_empty(&self) {}
    pub fn add(&self, a: i32, b: i32) -> i32 { a + b + self.bias }
}
"#;
        let rs_syms = inspect_file_symbols(Path::new("lib.rs"), rs_src).unwrap();
        assert!(!find_symbol_match(&rs_syms, "Calculator").unwrap().is_stub);
        assert!(find_symbol_match(&rs_syms, "stub_todo").unwrap().is_stub);
        assert!(find_symbol_match(&rs_syms, "stub_unimpl").unwrap().is_stub);
        assert!(find_symbol_match(&rs_syms, "stub_empty").unwrap().is_stub);
        assert!(!find_symbol_match(&rs_syms, "Calculator::add").unwrap().is_stub);

        let ts_src = r#"
export class Formatter {
  emptyStub(): string {}
  throwStub(): string { throw new Error("Not implemented"); }
  format(value: number): string { return value.toFixed(2); }
}
export const helperArrow = (x: number) => x * 2;
"#;
        let ts_syms = inspect_file_symbols(Path::new("fmt.ts"), ts_src).unwrap();
        assert!(find_symbol_match(&ts_syms, "emptyStub").unwrap().is_stub);
        assert!(find_symbol_match(&ts_syms, "throwStub").unwrap().is_stub);
        assert!(!find_symbol_match(&ts_syms, "Formatter.format").unwrap().is_stub);
        assert!(!find_symbol_match(&ts_syms, "helperArrow").unwrap().is_stub);
    }

    #[test]
    fn syntax_precheck_catches_invalid_syntax_and_passes_valid_code() {
        let broken_py = "def broken(x:\n    return x\n";
        let res = check_syntax(Path::new("bad.py"), broken_py);
        assert!(res.supported);
        assert!(res.has_error);
        assert!(!res.errors.is_empty());

        let valid_rs = "pub fn ok(x: i32) -> i32 { x + 1 }\n";
        let ok = check_syntax(Path::new("ok.rs"), valid_rs);
        assert!(ok.supported);
        assert!(!ok.has_error);
    }

    #[test]
    fn escalates_ast_repair_slices_from_local_line_to_enclosing_fn_to_parent_container() {
        let py_src = "\
from dataclasses import dataclass

@dataclass
class OrderWindow:
    start_day: int
    end_day: int

    def sibling_span(self) -> int:
        return self.end_day - self.start_day

    def validate(self, allow_equal: bool = True) -> bool:
        delta = self.end_day - self.start_day
        if allow_equal:
            return delta >= 0
        return bad_var > 0
";
        // Error is on line 15 (`return bad_var > 0`).
        let lvl1 = extract_repair_context(
            Path::new("window.py"),
            py_src,
            15,
            EscalationLevel::LocalSlice,
            2000,
        );
        assert!(lvl1.used_ast);
        assert!(lvl1.code_slice.contains("bad_var"));
        assert!(lvl1.imports.is_empty());
        assert!(lvl1.container_members.is_empty());

        let lvl2 = extract_repair_context(
            Path::new("window.py"),
            py_src,
            15,
            EscalationLevel::EnclosingScope,
            2000,
        );
        assert!(lvl2.used_ast);
        assert!(lvl2.scope_signature.as_deref().unwrap().contains("def validate"));
        assert!(lvl2.imports.iter().any(|i| i.contains("dataclass")));
        assert!(lvl2.locals_and_params.iter().any(|p| p.contains("allow_equal")));
        assert!(lvl2.locals_and_params.iter().any(|l| l.contains("delta")));
        assert!(lvl2.end_line - lvl2.start_line >= 3);

        let lvl3 = extract_repair_context(
            Path::new("window.py"),
            py_src,
            15,
            EscalationLevel::ParentContainer,
            4000,
        );
        assert!(lvl3.used_ast);
        assert!(lvl3.code_slice.contains("class OrderWindow"));
        assert!(lvl3.code_slice.contains("sibling_span"));
        assert!(!lvl3.container_members.is_empty());
        assert!(lvl3.start_line < lvl2.start_line);
    }
}
