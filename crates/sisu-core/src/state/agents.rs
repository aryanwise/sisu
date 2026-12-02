use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::StateError;

/// Parsed rules from a workspace `AGENTS.md` file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentsRules {
    /// Raw contents of `AGENTS.md` (empty if the file was absent).
    pub raw_content: String,
    /// Relative path patterns that the patcher must never modify.
    pub restricted_patterns: Vec<String>,
    /// Non-restricted project guidelines extracted from `AGENTS.md`.
    pub guidelines: Vec<String>,
}

impl AgentsRules {
    /// Loads `AGENTS.md` from the workspace root. Returns an empty ruleset if absent.
    pub fn load(workspace: &Path) -> Result<Self, StateError> {
        let path = workspace.join("AGENTS.md");
        match fs::read_to_string(&path) {
            Ok(content) => Ok(Self::parse(&content)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(StateError::Io { path, source: err }),
        }
    }

    /// Parses restricted path rules and guidelines from `AGENTS.md` markdown text.
    pub fn parse(content: &str) -> Self {
        let mut restricted_patterns = Vec::new();
        let mut guidelines = Vec::new();
        let mut in_restricted_section = false;
        let mut in_code_fence = false;

        for raw_line in content.lines() {
            let trimmed = raw_line.trim();
            if trimmed.starts_with("```") {
                in_code_fence = !in_code_fence;
                continue;
            }
            if in_code_fence || trimmed.is_empty() {
                continue;
            }

            if let Some(heading) = strip_markdown_heading(trimmed) {
                in_restricted_section = is_restricted_heading(heading);
                continue;
            }

            if let Some(inline) = extract_inline_directive(trimmed) {
                for pat in split_pattern_list(inline) {
                    push_unique(&mut restricted_patterns, pat);
                }
                continue;
            }

            if in_restricted_section {
                if let Some(bullet) = strip_bullet(trimmed) {
                    for pat in extract_patterns_from_bullet(bullet) {
                        push_unique(&mut restricted_patterns, pat);
                    }
                }
            } else if let Some(bullet) = strip_bullet(trimmed) {
                guidelines.push(bullet.to_string());
            }
        }

        Self {
            raw_content: content.to_string(),
            restricted_patterns,
            guidelines,
        }
    }

    /// Returns the first matching restricted rule if `rel_path` is protected.
    pub fn matching_rule(&self, rel_path: impl AsRef<Path>) -> Option<&str> {
        let normalized = normalize_rel_path(rel_path.as_ref());
        self.restricted_patterns
            .iter()
            .find(|pattern| glob_matches(pattern, &normalized))
            .map(String::as_str)
    }

    /// Returns `true` if `rel_path` matches any restricted / do-not-touch rule.
    pub fn is_restricted(&self, rel_path: impl AsRef<Path>) -> bool {
        self.matching_rule(rel_path).is_some()
    }

    /// Validates that `rel_path` is writable under `AGENTS.md` rules.
    pub fn check_writable(&self, rel_path: impl AsRef<Path>) -> Result<(), StateError> {
        let rel = rel_path.as_ref();
        if let Some(rule) = self.matching_rule(rel) {
            return Err(StateError::RestrictedPath {
                path: rel.to_path_buf(),
                rule: rule.to_string(),
            });
        }
        Ok(())
    }
}

fn strip_markdown_heading(line: &str) -> Option<&str> {
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = line[hashes..].trim();
    (!rest.is_empty()).then_some(rest)
}

fn is_restricted_heading(heading: &str) -> bool {
    let lower = heading.to_ascii_lowercase();
    [
        "do not touch",
        "do-not-touch",
        "restricted",
        "protected",
        "read-only",
        "readonly",
        "forbidden",
        "never modify",
    ]
    .iter()
    .any(|keyword| lower.contains(keyword))
}

fn strip_bullet(line: &str) -> Option<&str> {
    for prefix in ["- ", "* ", "+ "] {
        if let Some(rest) = line.strip_prefix(prefix) {
            let rest = rest.trim();
            return (!rest.is_empty()).then_some(rest);
        }
    }
    // Numbered bullet like `1. ...`
    let digit_len = line.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digit_len > 0 {
        let after = &line[digit_len..];
        if let Some(rest) = after
            .strip_prefix(". ")
            .or_else(|| after.strip_prefix(") "))
        {
            let rest = rest.trim();
            return (!rest.is_empty()).then_some(rest);
        }
    }
    None
}

fn extract_inline_directive(line: &str) -> Option<&str> {
    let candidate = strip_bullet(line).unwrap_or(line);
    let upper = candidate.to_ascii_uppercase();
    for prefix in [
        "DO NOT TOUCH:",
        "DO-NOT-TOUCH:",
        "RESTRICTED:",
        "PROTECTED:",
        "NEVER MODIFY:",
        "DENY:",
    ] {
        if upper.starts_with(prefix) {
            return Some(candidate[prefix.len()..].trim());
        }
    }
    None
}

fn extract_patterns_from_bullet(bullet: &str) -> Vec<String> {
    // Prefer explicit inline code spans (e.g., `` `migrations/**` — managed externally ``)
    let mut backticked = Vec::new();
    let mut rest = bullet;
    while let Some(start) = rest.find('`') {
        let after = &rest[start + 1..];
        if let Some(end) = after.find('`') {
            let token = after[..end].trim();
            if !token.is_empty() {
                backticked.push(normalize_pattern(token));
            }
            rest = &after[end + 1..];
        } else {
            break;
        }
    }
    if !backticked.is_empty() {
        return backticked;
    }

    // Otherwise take the leading path token before any commentary separator.
    let head = bullet
        .split(" — ")
        .next()
        .unwrap_or(bullet)
        .split(" - ")
        .next()
        .unwrap_or(bullet)
        .split(" (")
        .next()
        .unwrap_or(bullet)
        .split(" #")
        .next()
        .unwrap_or(bullet)
        .trim();

    split_pattern_list(head)
}

fn split_pattern_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|part| {
            part.trim()
                .trim_matches('`')
                .trim_matches('"')
                .trim_matches('\'')
        })
        .filter(|part| !part.is_empty())
        .map(normalize_pattern)
        .filter(|pat| !pat.is_empty())
        .collect()
}

fn normalize_pattern(pattern: &str) -> String {
    let cleaned = pattern.trim().replace('\\', "/");
    let cleaned = cleaned.strip_prefix("./").unwrap_or(&cleaned);
    cleaned.trim_start_matches('/').to_string()
}

fn normalize_rel_path(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let raw = raw.strip_prefix("./").unwrap_or(&raw);
    raw.trim_start_matches('/').to_string()
}

fn push_unique(list: &mut Vec<String>, item: String) {
    if !item.is_empty() && !list.contains(&item) {
        list.push(item);
    }
}

/// Matches a normalized relative path against a glob or directory prefix rule.
///
/// Supported syntax:
/// - Exact relative paths (e.g. `Cargo.lock`, `src/config.rs`)
/// - Directory prefixes ending with `/` (e.g. `migrations/` matches `migrations/001.sql`)
/// - Single-segment wildcard `*` and single-char `?`
/// - Recursive wildcard `**` (e.g. `migrations/**`, `**/*.secret`)
/// - Bare extension patterns without `/` (e.g. `*.lock` matches `sub/pkg.lock`)
pub fn glob_matches(pattern: &str, path: &str) -> bool {
    let pat = normalize_pattern(pattern);
    let target = path
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_start_matches('/')
        .to_string();

    if pat.is_empty() || target.is_empty() {
        return false;
    }

    // Directory rule like `migrations/` or `.sisu/`
    if let Some(dir) = pat.strip_suffix('/') {
        return target == dir || target.starts_with(&format!("{dir}/"));
    }

    // Exact match or directory prefix when pattern has no glob characters and target is nested under it
    if !pat.contains('*') && !pat.contains('?') {
        if target == pat || target.starts_with(&format!("{pat}/")) {
            return true;
        }
        // Basename match for bare filenames like `.env` -> `services/.env`? Keep exact for plain names
        // unless wildcard is used, so `config.rs` won't accidentally block `sub/config.rs` unless specified.
        return false;
    }

    // Bare wildcard without slash (e.g. `*.lock`, `.env.*`) matches either full path or basename.
    if !pat.contains('/') {
        let basename = target.rsplit('/').next().unwrap_or(&target);
        return wildcard_match(&pat, &target, false) || wildcard_match(&pat, basename, false);
    }

    let pat_segments: Vec<&str> = pat.split('/').collect();
    let path_segments: Vec<&str> = target.split('/').collect();
    match_segments(&pat_segments, &path_segments)
}

fn match_segments(pat: &[&str], path: &[&str]) -> bool {
    if pat.is_empty() {
        return path.is_empty();
    }
    if pat[0] == "**" {
        // `**` matches zero or more path segments.
        if match_segments(&pat[1..], path) {
            return true;
        }
        return !path.is_empty() && match_segments(pat, &path[1..]);
    }
    if path.is_empty() {
        return false;
    }
    wildcard_match(pat[0], path[0], false) && match_segments(&pat[1..], &path[1..])
}

fn wildcard_match(pattern: &str, text: &str, star_crosses_slash: bool) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(s_idx) = star_idx {
            if !star_crosses_slash && t[match_idx] == '/' {
                return false;
            }
            match_idx += 1;
            ti = match_idx;
            pi = s_idx + 1;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_restricted_sections_and_inline_directives() {
        let md = r#"
# Project Rules

## Guidelines
- Keep functions small and well-typed.

## Do Not Touch
- `.env`
- `migrations/**` — generated SQL migrations
- Cargo.lock (managed by cargo)
- secrets/

## Other Notes
- DO NOT TOUCH: src/generated/api.rs, *.pem
"#;
        let rules = AgentsRules::parse(md);
        assert!(rules.is_restricted(".env"));
        assert!(rules.is_restricted("./.env"));
        assert!(rules.is_restricted("migrations/001_init.sql"));
        assert!(rules.is_restricted("migrations/nested/002.sql"));
        assert!(rules.is_restricted("Cargo.lock"));
        assert!(rules.is_restricted("secrets/keys.json"));
        assert!(rules.is_restricted("src/generated/api.rs"));
        assert!(rules.is_restricted("certs/dev.pem"));
        assert!(!rules.is_restricted("src/lib.rs"));
        assert_eq!(rules.guidelines.len(), 1);
    }
}
