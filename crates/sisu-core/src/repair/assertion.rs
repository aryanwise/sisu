//! Resolves a narrow class of test-only tracebacks to their implementation.

use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use tree_sitter::Node;

use crate::repair::tree_sitter::parser_for_path;
use crate::runner::diagnostics::looks_like_test_file;
use crate::{Diagnostic, DiagnosticLanguage};

pub(crate) fn is_python_test_assertion(diagnostic: &Diagnostic) -> bool {
    diagnostic.language == DiagnosticLanguage::Python
        && diagnostic.code.as_deref() == Some("AssertionError")
        && looks_like_test_file(&diagnostic.file)
}

/// Returns the source definition when a failed assertion calls exactly one named,
/// top-level import with a local implementation. Other assertions remain unrepairable
/// when the only diagnostic location is the test itself.
pub(crate) fn implementation_for_assertion(
    workspace: &Path,
    diagnostic: &Diagnostic,
) -> Option<Diagnostic> {
    let root = workspace.canonicalize().ok()?;
    let test = workspace.join(&diagnostic.file).canonicalize().ok()?;
    if !test.starts_with(&root) {
        return None;
    }
    let source = read_source(&test)?;
    let mut parser = parser_for_path(&test).ok()?;
    let tree = parser.parse(&source, None)?;
    let calls = assertion_calls(tree.root_node(), diagnostic.line.checked_sub(1)?, &source);
    if calls.is_empty() {
        return None;
    }

    let mut locations = HashSet::new();
    let node = tree.root_node();
    let mut children = node.walk();
    for import in node
        .named_children(&mut children)
        .filter(|child| child.kind() == "import_from_statement")
    {
        let Some(module) = import
            .child_by_field_name("module_name")
            .filter(|module| module.kind() == "dotted_name")
        else {
            continue;
        };
        let module = module.utf8_text(source.as_bytes()).ok()?;
        let mut names = import.walk();
        for binding in import.children_by_field_name("name", &mut names) {
            let (name, local) = if binding.kind() == "aliased_import" {
                (
                    binding.child_by_field_name("name")?,
                    binding.child_by_field_name("alias")?,
                )
            } else {
                (binding, binding)
            };
            if !calls.contains(local.utf8_text(source.as_bytes()).ok()?) {
                continue;
            }
            let name = name.utf8_text(source.as_bytes()).ok()?;
            for path in module_paths(module) {
                let full = root.join(path);
                let Ok(full) = full.canonicalize() else {
                    continue;
                };
                let Ok(path) = full.strip_prefix(&root) else {
                    continue;
                };
                if looks_like_test_file(path) {
                    continue;
                }
                if let Some((line, column)) = definition_location(&mut parser, &full, name) {
                    locations.insert((path.to_owned(), line, column));
                }
            }
        }
    }
    if locations.len() != 1 {
        return None;
    }
    let (path, line, column) = locations.into_iter().next()?;
    Some(Diagnostic {
        file: path,
        line,
        column: Some(column),
        ..diagnostic.clone()
    })
}

fn assertion_calls<'a>(root: Node<'_>, row: usize, source: &'a str) -> HashSet<&'a str> {
    let mut calls = HashSet::new();
    let mut nodes = vec![root];
    while let Some(node) = nodes.pop() {
        if row < node.start_position().row || row > node.end_position().row {
            continue;
        }
        let is_assertion_method = node.kind() == "call"
            && node
                .child_by_field_name("function")
                .filter(|node| node.kind() == "attribute")
                .and_then(|node| node.child_by_field_name("attribute"))
                .and_then(|node| node.utf8_text(source.as_bytes()).ok())
                .is_some_and(|name| name.starts_with("assert"));
        if node.kind() == "assert_statement" || is_assertion_method {
            let mut assertion = vec![node];
            while let Some(child) = assertion.pop() {
                if child.kind() == "call"
                    && let Some(function) = child
                        .child_by_field_name("function")
                        .filter(|node| node.kind() == "identifier")
                    && let Ok(name) = function.utf8_text(source.as_bytes())
                {
                    calls.insert(name);
                }
                assertion.extend(child.named_children(&mut child.walk()));
            }
        } else {
            nodes.extend(node.named_children(&mut node.walk()));
        }
    }
    calls
}

fn module_paths(module: &str) -> [PathBuf; 4] {
    let module: PathBuf = module.split('.').collect();
    let base = Path::new("src").join(&module);
    [
        module.with_extension("py"),
        module.join("__init__.py"),
        base.with_extension("py"),
        base.join("__init__.py"),
    ]
}

fn definition_location(
    parser: &mut tree_sitter::Parser,
    path: &Path,
    name: &str,
) -> Option<(usize, usize)> {
    let source = read_source(path)?;
    let tree = parser.parse(&source, None)?;
    let root = tree.root_node();
    let mut cursor = root.walk();
    let mut definitions = root.named_children(&mut cursor).filter_map(|node| {
        let node = if node.kind() == "decorated_definition" {
            node.child_by_field_name("definition")?
        } else {
            node
        };
        if node.kind() != "function_definition" {
            return None;
        }
        let identifier = node.child_by_field_name("name")?;
        (identifier.utf8_text(source.as_bytes()).ok()? == name)
            .then_some(identifier.start_position())
    });
    let position = definitions.next()?;
    if definitions.next().is_some() {
        return None;
    }
    Some((position.row + 1, position.column + 1))
}

fn read_source(path: &Path) -> Option<String> {
    const MAX_SOURCE_BYTES: u64 = 256 * 1024;
    if !path.is_file() {
        return None;
    }
    let mut source = String::new();
    File::open(path)
        .ok()?
        .take(MAX_SOURCE_BYTES + 1)
        .read_to_string(&mut source)
        .ok()?;
    (source.len() as u64 <= MAX_SOURCE_BYTES).then_some(source)
}
