use std::collections::HashMap;
use std::fs;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use tree_sitter::Node;

use super::SafePatchError;
use super::generated::{WriteCandidate, commit_candidates};
use super::sanitizer::{detect_lazy_truncation, strip_prose_and_fences};
use crate::knowledge::CodeContext;
use crate::models::FilePatch;
use crate::repair::tree_sitter::{
    CodeSlice, LanguageError, PatchError, SliceKind, parser_for_path,
};
use crate::state::AgentsRules;

/// Summary of one validated and atomically applied file edit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppliedPatch {
    pub file: PathBuf,
    pub bytes_before: usize,
    pub bytes_after: usize,
    pub syntax_checked: bool,
}

/// Enforces sanitization, lazy-truncation rejection, `AGENTS.md` restricted path rules,
/// Tree-sitter syntax verification, and atomic disk writes via `repair::tree_sitter::apply_patch`.
#[derive(Debug, Clone, Default)]
pub struct SafePatcher;

impl SafePatcher {
    pub fn new() -> Self {
        Self
    }

    /// Validates all patches transactionally in memory, checks syntax via Tree-sitter, and
    /// atomically commits them to disk only if every patch passes every safety gate.
    pub fn apply_patches(
        &self,
        workspace: &Path,
        agents: &AgentsRules,
        patches: &[FilePatch],
        active_context: Option<&CodeContext>,
    ) -> Result<Vec<AppliedPatch>, SafePatchError> {
        self.try_apply_patches(workspace, agents, patches, active_context, |_, _, _| Ok(()))
    }

    pub(crate) fn try_apply_patches(
        &self,
        workspace: &Path,
        agents: &AgentsRules,
        patches: &[FilePatch],
        active_context: Option<&CodeContext>,
        mut observe: impl FnMut(&Path, &str, &str) -> Result<(), SafePatchError>,
    ) -> Result<Vec<AppliedPatch>, SafePatchError> {
        if patches.is_empty() {
            return Err(SafePatchError::EmptyPatchSet);
        }

        let canon_workspace = workspace
            .canonicalize()
            .map_err(|source| SafePatchError::Io {
                path: workspace.to_path_buf(),
                source,
            })?;

        // Stage per-file edits in memory first so any failure aborts with zero disk writes.
        struct StagedFile {
            original_source: String,
            current_source: String,
            edited: bool,
        }

        let mut staged_order: Vec<PathBuf> = Vec::new();
        let mut staged: HashMap<PathBuf, StagedFile> = HashMap::new();

        for patch in patches {
            let rel_path = normalize_safe_relative_path(&patch.file)?;
            // Gate 1: Enforce AGENTS.md restricted / do-not-touch rules before reading or touching disk.
            if let Some(rule) = agents.matching_rule(&rel_path) {
                return Err(SafePatchError::RestrictedPath {
                    path: rel_path,
                    rule: rule.to_string(),
                });
            }

            let full_path = workspace.join(&rel_path);
            verify_inside_workspace(&canon_workspace, &full_path, &rel_path)?;

            // Gate 2: Strip conversational prose & markdown fences from LLM output.
            let cleaned_original = strip_prose_and_fences(&patch.original_snippet);
            let cleaned_replacement = strip_prose_and_fences(&patch.replacement_snippet);

            // Gate 3: Reject lazy placeholder truncations (`// ...`, `# ...`, etc.).
            if let Some(violation) =
                detect_lazy_truncation(&rel_path, &cleaned_original, &cleaned_replacement)
            {
                return Err(SafePatchError::LazyTruncation {
                    file: rel_path,
                    line: violation.line_number,
                    line_text: violation.line_text,
                    reason: violation.reason,
                });
            }

            if !staged.contains_key(&rel_path) {
                let original_source =
                    fs::read_to_string(&full_path).map_err(|source| SafePatchError::Io {
                        path: full_path.clone(),
                        source,
                    })?;
                if active_context.is_some_and(|context| {
                    context.file == rel_path && context.original_source != original_source
                }) {
                    return Err(PatchError::StaleSource.into());
                }
                staged_order.push(rel_path.clone());
                staged.insert(
                    rel_path.clone(),
                    StagedFile {
                        current_source: original_source.clone(),
                        original_source,
                        edited: false,
                    },
                );
            }

            let entry = staged.get_mut(&rel_path).expect("staged entry inserted");

            // Locate exact target byte range in current staged content.
            let matching_ctx = active_context.filter(|ctx| ctx.file == rel_path && !entry.edited);

            let range = locate_target_range(
                &entry.current_source,
                &patch.original_snippet,
                &cleaned_original,
                matching_ctx,
                &rel_path,
            )?;

            // Compute next staged text in memory.
            let mut next = String::with_capacity(
                entry.current_source.len() - (range.end - range.start) + cleaned_replacement.len(),
            );
            next.push_str(&entry.current_source[..range.start]);
            next.push_str(&cleaned_replacement);
            next.push_str(&entry.current_source[range.end..]);
            entry.edited = true;
            entry.current_source = next;
        }

        // Gate 4: Validate Tree-sitter syntax on EVERY candidate file BEFORE writing ANY file.
        let mut candidates = Vec::new();
        for rel_path in staged_order {
            let entry = &staged[&rel_path];
            if entry.current_source == entry.original_source {
                continue;
            }
            let syntax_checked =
                validate_syntax(&workspace.join(&rel_path), &rel_path, &entry.current_source)?;
            candidates.push(WriteCandidate {
                path: rel_path,
                before: Some(&entry.original_source),
                after: &entry.current_source,
                syntax_checked,
            });
        }
        if candidates.is_empty() {
            return Err(SafePatchError::NoChanges);
        }
        for candidate in &candidates {
            observe(&candidate.path, candidate.before.unwrap(), candidate.after)?;
        }
        commit_candidates(&canon_workspace, candidates)
    }
}

/// Parses `candidate_source` with Tree-sitter for supported languages and rejects any syntax error.
/// Returns `Ok(true)` if syntax-checked and valid, `Ok(false)` if the file extension has no
/// Tree-sitter grammar.
pub fn validate_syntax(
    full_path: &Path,
    rel_path: &Path,
    candidate_source: &str,
) -> Result<bool, SafePatchError> {
    let mut parser = match parser_for_path(full_path) {
        Ok(p) => p,
        Err(LanguageError::UnsupportedPath(_)) => return Ok(false),
        Err(err) => return Err(SafePatchError::ParserInit(err.to_string())),
    };

    let Some(tree) = parser.parse(candidate_source, None) else {
        return Err(SafePatchError::SyntaxError {
            file: rel_path.to_path_buf(),
            line: 1,
            column: 1,
            snippet: "Tree-sitter returned no syntax tree".into(),
        });
    };

    let root = tree.root_node();
    if root.has_error() {
        let (line, column, snippet) = find_first_syntax_error(root, candidate_source);
        return Err(SafePatchError::SyntaxError {
            file: rel_path.to_path_buf(),
            line,
            column,
            snippet,
        });
    }

    Ok(true)
}

fn find_first_syntax_error(root: Node<'_>, source: &str) -> (usize, usize, String) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.is_error() || node.is_missing() {
            let pos = node.start_position();
            let raw = source.get(node.byte_range()).unwrap_or("").trim();
            let snippet = if raw.is_empty() {
                format!("missing or malformed `{}`", node.kind())
            } else {
                raw.chars().take(80).collect()
            };
            return (pos.row + 1, pos.column + 1, snippet);
        }
        // Push children in reverse so we traverse left-to-right.
        let count = node.child_count();
        for idx in (0..count).rev() {
            if let Some(child) = node.child(idx)
                && (child.has_error() || child.is_error() || child.is_missing())
            {
                stack.push(child);
            }
        }
    }
    (1, 1, "syntax error detected by Tree-sitter".into())
}

fn locate_target_range(
    source: &str,
    raw_original: &str,
    cleaned_original: &str,
    ctx: Option<&CodeContext>,
    rel_path: &Path,
) -> Result<Range<usize>, SafePatchError> {
    if let Some(c) = ctx
        && (raw_original == c.slice_text
            || cleaned_original == c.slice_text
            || raw_original.trim() == c.slice_text.trim()
            || cleaned_original.trim() == c.slice_text.trim())
        && source.get(c.byte_range.clone()) == Some(c.slice_text.as_str())
    {
        return Ok(c.byte_range.clone());
    }

    for candidate in [raw_original, cleaned_original] {
        if candidate.is_empty() {
            continue;
        }
        let matches: Vec<usize> = source
            .match_indices(candidate)
            .map(|(idx, _)| idx)
            .collect();
        if matches.len() == 1 {
            let start = matches[0];
            return Ok(start..start + candidate.len());
        }
        if matches.len() > 1 {
            return Err(SafePatchError::AmbiguousSnippet {
                file: rel_path.to_path_buf(),
                matches: matches.len(),
            });
        }
    }

    Err(SafePatchError::SnippetNotFound {
        file: rel_path.to_path_buf(),
    })
}

pub(super) fn make_code_slice(source: &str, range: Range<usize>) -> CodeSlice<'_> {
    let start_line = source[..range.start]
        .bytes()
        .filter(|&b| b == b'\n')
        .count()
        + 1;
    let end_line = source[..range.end].bytes().filter(|&b| b == b'\n').count() + 1;
    CodeSlice {
        text: &source[range.clone()],
        start_line,
        end_line,
        byte_range: range,
        kind: SliceKind::EnclosingScope,
    }
}

pub(crate) fn normalize_safe_relative_path(raw: &str) -> Result<PathBuf, SafePatchError> {
    let trimmed = raw.trim().replace('\\', "/");
    if trimmed.is_empty() {
        return Err(SafePatchError::PathEscape {
            path: PathBuf::from(raw),
        });
    }
    let cleaned = trimmed.strip_prefix("./").unwrap_or(&trimmed);
    let path = Path::new(cleaned);
    if path.is_absolute() {
        return Err(SafePatchError::PathEscape {
            path: path.to_path_buf(),
        });
    }
    let mut normalized = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(part) => normalized.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(SafePatchError::PathEscape {
                    path: path.to_path_buf(),
                });
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        return Err(SafePatchError::PathEscape {
            path: PathBuf::from(raw),
        });
    }
    if normalized.components().any(|part| {
        let name = part.as_os_str().to_string_lossy();
        [".git", ".sisu", "AGENTS.md"]
            .iter()
            .any(|reserved| name.eq_ignore_ascii_case(reserved))
    }) {
        return Err(SafePatchError::ReservedPath { path: normalized });
    }
    if normalized
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            [
                "Cargo.lock",
                "package-lock.json",
                "npm-shrinkwrap.json",
                "uv.lock",
                "requirements-sisu.txt",
            ]
            .iter()
            .any(|managed| name.eq_ignore_ascii_case(managed))
        })
    {
        return Err(SafePatchError::ReservedPath { path: normalized });
    }
    Ok(normalized)
}

fn verify_inside_workspace(
    canon_workspace: &Path,
    full_path: &Path,
    rel_path: &Path,
) -> Result<(), SafePatchError> {
    let meta = fs::symlink_metadata(full_path).map_err(|source| SafePatchError::Io {
        path: full_path.to_path_buf(),
        source,
    })?;
    if meta.file_type().is_symlink() {
        return Err(SafePatchError::PathEscape {
            path: rel_path.to_path_buf(),
        });
    }
    let canon = full_path
        .canonicalize()
        .map_err(|source| SafePatchError::Io {
            path: full_path.to_path_buf(),
            source,
        })?;
    if !canon.starts_with(canon_workspace) {
        return Err(SafePatchError::PathEscape {
            path: rel_path.to_path_buf(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_agents_rules_truncation_and_syntax_before_writing() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("src")).unwrap();
        fs::create_dir_all(tmp.path().join("migrations")).unwrap();

        let src_path = tmp.path().join("src/lib.rs");
        let mig_path = tmp.path().join("migrations/001.rs");
        fs::write(
            &src_path,
            "pub fn add(a: i32, b: i32) -> i32 {\n    a - b\n}\n",
        )
        .unwrap();
        fs::write(&mig_path, "pub fn migrate() {}\n").unwrap();

        let agents = AgentsRules::parse("## Do Not Touch\n- `migrations/**`\n");
        let patcher = SafePatcher::new();

        // 1. Restricted path rejected
        let restricted = patcher.apply_patches(
            tmp.path(),
            &agents,
            &[FilePatch {
                file: "migrations/001.rs".into(),
                original_snippet: "pub fn migrate() {}".into(),
                replacement_snippet: "pub fn migrate() { /* changed */ }".into(),
            }],
            None,
        );
        assert!(matches!(
            restricted,
            Err(SafePatchError::RestrictedPath { .. })
        ));

        // 2. Lazy truncation rejected
        let truncated = patcher.apply_patches(
            tmp.path(),
            &agents,
            &[FilePatch {
                file: "src/lib.rs".into(),
                original_snippet: "pub fn add(a: i32, b: i32) -> i32 {\n    a - b\n}".into(),
                replacement_snippet: "pub fn add(a: i32, b: i32) -> i32 {\n    // ...\n}".into(),
            }],
            None,
        );
        assert!(matches!(
            truncated,
            Err(SafePatchError::LazyTruncation { .. })
        ));

        // 3. Syntax error rejected before disk write
        let bad_syntax = patcher.apply_patches(
            tmp.path(),
            &agents,
            &[FilePatch {
                file: "src/lib.rs".into(),
                original_snippet: "pub fn add(a: i32, b: i32) -> i32 {\n    a - b\n}".into(),
                replacement_snippet: "pub fn add(a: i32, b: i32) -> i32 {\n    a + ;\n".into(),
            }],
            None,
        );
        assert!(matches!(
            bad_syntax,
            Err(SafePatchError::SyntaxError { .. })
        ));
        // Original file on disk must still be untouched!
        assert!(fs::read_to_string(&src_path).unwrap().contains("a - b"));

        // 4. Valid patch wrapped in conversational prose + markdown fences succeeds!
        let ok = patcher
            .apply_patches(
                tmp.path(),
                &agents,
                &[FilePatch {
                    file: "src/lib.rs".into(),
                    original_snippet: "pub fn add(a: i32, b: i32) -> i32 {\n    a - b\n}".into(),
                    replacement_snippet: "Here is the fixed code:\n```rust\npub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n```\nHope this helps!".into(),
                }],
                None,
            )
            .unwrap();
        assert_eq!(ok.len(), 1);
        assert!(ok[0].syntax_checked);
        assert_eq!(
            fs::read_to_string(&src_path).unwrap(),
            "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n"
        );
    }
}
