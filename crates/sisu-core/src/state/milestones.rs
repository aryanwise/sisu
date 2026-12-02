use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::StateError;

/// The single active (`[>]`) milestone extracted from `.sisu/milestones.md`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveMilestone {
    /// Optional milestone ID prefix such as `M1`, `M2`.
    pub id: Option<String>,
    /// Milestone headline without the `[>]` marker or ID prefix.
    pub title: String,
    /// Indented detail / acceptance criteria lines belonging only to this milestone.
    pub details: Vec<String>,
    /// Original trimmed block for prompt inclusion.
    pub raw_block: String,
    /// 1-based line number of the `[>]` marker in `.sisu/milestones.md`.
    pub line_number: usize,
}

impl ActiveMilestone {
    /// Formats the milestone concisely for inclusion inside `<milestone>`.
    pub fn render_concise(&self) -> String {
        let mut out = match &self.id {
            Some(id) => format!("{id}: {}", self.title),
            None => self.title.clone(),
        };
        for detail in &self.details {
            out.push_str("\n- ");
            out.push_str(detail);
        }
        out
    }
}

/// Loads `.sisu/milestones.md` and extracts ONLY the single `[>]` active milestone.
/// Returns `Ok(None)` if `.sisu/milestones.md` does not exist or has no `[>]` entry.
pub fn load_active_milestone(workspace: &Path) -> Result<Option<ActiveMilestone>, StateError> {
    let path = workspace.join(".sisu/milestones.md");
    match fs::read_to_string(&path) {
        Ok(content) => parse_active_milestone(&content),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(StateError::Io { path, source: err }),
    }
}

/// Parses `.sisu/milestones.md` markdown content and returns only the single `[>]` milestone.
/// Fails with `StateError::MultipleActiveMilestones` if more than one `[>]` marker is present.
pub fn parse_active_milestone(content: &str) -> Result<Option<ActiveMilestone>, StateError> {
    let lines: Vec<&str> = content.lines().collect();
    let mut active_indices = Vec::new();

    for (idx, line) in lines.iter().enumerate() {
        if extract_active_headline(line).is_some() {
            active_indices.push(idx);
        }
    }

    if active_indices.is_empty() {
        return Ok(None);
    }
    if active_indices.len() > 1 {
        return Err(StateError::MultipleActiveMilestones {
            count: active_indices.len(),
            lines: active_indices.iter().map(|i| i + 1).collect(),
        });
    }

    let start_idx = active_indices[0];
    let headline = extract_active_headline(lines[start_idx]).unwrap_or_default();
    let (id, title) = split_milestone_id(headline);

    let base_indent = leading_spaces(lines[start_idx]);
    let is_heading_style = lines[start_idx].trim_start().starts_with('#');

    let mut details = Vec::new();
    let mut raw_lines = vec![lines[start_idx].trim_end().to_string()];

    for &line in &lines[start_idx + 1..] {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            // Stop at blank line for list-style items only if the next non-blank isn't indented;
            // keep it simple: stop if we hit another milestone marker or heading.
            if !is_heading_style {
                continue;
            }
            continue;
        }
        if is_any_milestone_marker(line) || trimmed.starts_with('#') {
            break;
        }
        if !is_heading_style && leading_spaces(line) <= base_indent {
            break;
        }

        raw_lines.push(line.trim_end().to_string());
        let cleaned_detail = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("+ "))
            .unwrap_or(trimmed)
            .trim();
        if !cleaned_detail.is_empty() {
            details.push(cleaned_detail.to_string());
        }
    }

    Ok(Some(ActiveMilestone {
        id,
        title,
        details,
        raw_block: raw_lines.join("\n"),
        line_number: start_idx + 1,
    }))
}

/// Marks the active `[>]` milestone in `.sisu/milestones.md` as completed (`[x]`).
/// Returns `Ok(true)` if a milestone was updated, `Ok(false)` if none was active.
pub fn mark_active_milestone_completed(workspace: &Path) -> Result<bool, StateError> {
    let path = workspace.join(".sisu/milestones.md");
    let content = match fs::read_to_string(&path) {
        Ok(c) => c,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(StateError::Io { path, source: err }),
    };

    let Some(active) = parse_active_milestone(&content)? else {
        return Ok(false);
    };

    let mut lines: Vec<String> = content.lines().map(str::to_string).collect();
    let idx = active.line_number - 1;
    if let Some(line) = lines.get_mut(idx) {
        *line = line.replacen("[>]", "[x]", 1);
    }
    let mut updated = lines.join("\n");
    if content.ends_with('\n') {
        updated.push('\n');
    }
    fs::write(&path, updated).map_err(|source| StateError::Io { path, source })?;
    Ok(true)
}

fn extract_active_headline(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    // Bullet checklist style: `- [>] ...`, `* [>] ...`, `+ [>] ...`
    for prefix in ["- [>]", "* [>]", "+ [>]", "[>]"] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            return Some(rest.trim());
        }
    }
    // Markdown heading style: `## [>] M2: ...`
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) {
        let after_hashes = trimmed[hashes..].trim_start();
        if let Some(rest) = after_hashes.strip_prefix("[>]") {
            return Some(rest.trim());
        }
    }
    None
}

fn is_any_milestone_marker(line: &str) -> bool {
    let trimmed = line.trim();
    for marker in ["[x]", "[X]", "[ ]", "[>]", "[!]"] {
        if trimmed.starts_with(marker)
            || trimmed.starts_with(&format!("- {marker}"))
            || trimmed.starts_with(&format!("* {marker}"))
            || trimmed.starts_with(&format!("+ {marker}"))
        {
            return true;
        }
    }
    false
}

fn split_milestone_id(headline: &str) -> (Option<String>, String) {
    if let Some((prefix, rest)) = headline.split_once(':') {
        let candidate = prefix.trim();
        if !candidate.is_empty()
            && candidate.len() <= 16
            && candidate
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return (Some(candidate.to_string()), rest.trim().to_string());
        }
    }
    (None, headline.trim().to_string())
}

fn leading_spaces(line: &str) -> usize {
    line.bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .map(|b| if b == b'\t' { 4 } else { 1 })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_only_single_active_milestone_and_its_details() {
        let md = r#"# Milestones

- [x] M1: Initialize crate
  - Done when: Cargo.toml exists
- [>] M2: Fix API signature mismatch
  - Target: src/lib.rs
  - Done when: cargo check passes
- [ ] M3: Add benchmarks
  - Should not be included
"#;
        let active = parse_active_milestone(md).unwrap().unwrap();
        assert_eq!(active.id.as_deref(), Some("M2"));
        assert_eq!(active.title, "Fix API signature mismatch");
        assert_eq!(
            active.details,
            vec!["Target: src/lib.rs", "Done when: cargo check passes"]
        );
        assert_eq!(active.line_number, 5);
        assert!(!active.raw_block.contains("M1"));
        assert!(!active.raw_block.contains("M3"));
    }

    #[test]
    fn rejects_multiple_active_milestones() {
        let md = "- [>] M1: First\n- [>] M2: Second\n";
        let err = parse_active_milestone(md).unwrap_err();
        assert!(matches!(
            err,
            StateError::MultipleActiveMilestones { count: 2, .. }
        ));
    }
}
