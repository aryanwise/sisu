use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

/// Details of a detected lazy LLM placeholder truncation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TruncationViolation {
    pub line_number: usize,
    pub line_text: String,
    pub reason: String,
}

/// Strips conversational prose and markdown code fences from an LLM code snippet while
/// preserving exact internal indentation.
pub fn strip_prose_and_fences(raw: &str) -> String {
    // 1. If a fenced markdown block exists anywhere in the response, extract its inner code verbatim.
    if let Some(fenced) = extract_first_fenced_block(raw) {
        return fenced;
    }

    // 2. Otherwise strip obvious leading/trailing conversational prose lines without touching
    //    indentation on remaining code lines.
    let lines: Vec<&str> = raw.lines().collect();
    if lines.is_empty() {
        return String::new();
    }

    let mut start = 0usize;
    while start < lines.len() && (lines[start].trim().is_empty() || is_leading_prose(lines[start]))
    {
        start += 1;
    }

    let mut end = lines.len();
    while end > start && (lines[end - 1].trim().is_empty() || is_trailing_prose(lines[end - 1])) {
        end -= 1;
    }

    if start >= end {
        return raw.trim().to_string();
    }

    lines[start..end].join("\n")
}

/// Extracts the JSON object payload from raw LLM text that may contain conversational prose
/// and/or markdown fences (used by `RigRuntime` and direct patch parsers).
pub fn extract_json_block(raw: &str) -> String {
    let unfenced = extract_first_fenced_block(raw).unwrap_or_else(|| raw.trim().to_string());
    let trimmed = unfenced.trim();
    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        return trimmed.to_string();
    }

    // Find the first balanced `{ ... }` JSON object respecting strings and escapes.
    let bytes = trimmed.as_bytes();
    let Some(start) = bytes.iter().position(|&b| b == b'{') else {
        return trimmed.to_string();
    };
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (offset, &b) in bytes[start..].iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return trimmed[start..=start + offset].to_string();
                }
            }
            _ => {}
        }
    }
    trimmed[start..].to_string()
}

fn extract_first_fenced_block(raw: &str) -> Option<String> {
    let mut in_fence = false;
    let mut body_lines: Vec<&str> = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if !in_fence {
            if trimmed.starts_with("```") {
                in_fence = true;
            }
        } else if trimmed == "```" || trimmed.starts_with("```") {
            return Some(body_lines.join("\n"));
        } else {
            body_lines.push(line);
        }
    }
    None
}

fn is_leading_prose(line: &str) -> bool {
    let lower = line.trim().to_ascii_lowercase();
    let prefixes = [
        "here is ",
        "here's ",
        "sure,",
        "sure!",
        "certainly",
        "below is ",
        "the fixed ",
        "fixed code",
        "updated code",
        "replacement:",
        "solution:",
    ];
    prefixes.iter().any(|p| lower.starts_with(p)) && lower.ends_with(':')
        || lower.starts_with("here is the ")
        || lower.starts_with("here's the ")
        || lower.starts_with("sure, here")
        || lower.starts_with("sure! here")
}

fn is_trailing_prose(line: &str) -> bool {
    let lower = line.trim().to_ascii_lowercase();
    let prefixes = [
        "hope this helps",
        "let me know if",
        "this fixes ",
        "this resolves ",
        "this replaces ",
        "explanation:",
        "note:",
    ];
    prefixes.iter().any(|p| lower.starts_with(p))
}

/// Rejects lazy LLM truncation placeholders such as `// ...`, `# ...`, `/* ... */`,
/// `// existing code`, `# rest of code`, or newly introduced standalone `...` lines.
pub fn detect_lazy_truncation(
    path: &Path,
    original: &str,
    replacement: &str,
) -> Option<TruncationViolation> {
    static COMMENT_ELLIPSIS_RE: OnceLock<Regex> = OnceLock::new();
    static PLACEHOLDER_PHRASE_RE: OnceLock<Regex> = OnceLock::new();

    let comment_ellipsis = COMMENT_ELLIPSIS_RE.get_or_init(|| {
        Regex::new(r"^\s*(?://|#|/\*)\s*\.{3,}").expect("valid comment ellipsis regex")
    });
    let placeholder_phrase = PLACEHOLDER_PHRASE_RE.get_or_init(|| {
        Regex::new(
            r"(?i)^\s*(?://|#|/\*)\s*(?:rest of|remaining|existing|unchanged|omitted|same as before|keep existing|code unchanged)\b",
        )
        .expect("valid placeholder phrase regex")
    });

    let is_pyi_stub = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("pyi"));

    let orig_lines: Vec<&str> = original.lines().map(str::trim).collect();

    for (idx, line) in replacement.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Do not reject a line that already existed verbatim in the original snippet.
        if orig_lines.contains(&trimmed) {
            continue;
        }

        if comment_ellipsis.is_match(line) {
            return Some(TruncationViolation {
                line_number: idx + 1,
                line_text: trimmed.to_string(),
                reason: "lazy comment ellipsis truncation (`// ...` or `# ...`)".into(),
            });
        }
        if placeholder_phrase.is_match(line) {
            return Some(TruncationViolation {
                line_number: idx + 1,
                line_text: trimmed.to_string(),
                reason: "lazy placeholder comment omitting existing code".into(),
            });
        }
        if !is_pyi_stub && trimmed == "..." {
            return Some(TruncationViolation {
                line_number: idx + 1,
                line_text: trimmed.to_string(),
                reason: "newly introduced bare `...` truncation placeholder".into(),
            });
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_prose_and_markdown_fences_preserving_indentation() {
        let raw = "Sure! Here is the fixed function:\n```rust\nfn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n```\nHope this helps!";
        assert_eq!(
            strip_prose_and_fences(raw),
            "fn add(a: i32, b: i32) -> i32 {\n    a + b\n}"
        );

        let no_fence = "Here is the fixed code:\n    return user.model_dump()\nHope this helps!";
        assert_eq!(
            strip_prose_and_fences(no_fence),
            "    return user.model_dump()"
        );
    }

    #[test]
    fn extracts_json_surrounded_by_conversational_prose() {
        let raw = "Here is the JSON patch:\n{\"patches\": [], \"add_dependencies\": []}\nLet me know if you need more.";
        assert_eq!(
            extract_json_block(raw),
            "{\"patches\": [], \"add_dependencies\": []}"
        );
    }

    #[test]
    fn detects_lazy_truncations_without_false_positives() {
        let orig = "fn f() {\n    let a = 1;\n    let b = 2;\n}";
        assert!(
            detect_lazy_truncation(
                Path::new("src/lib.rs"),
                orig,
                "fn f() {\n    // ... rest of function\n}"
            )
            .is_some()
        );
        assert!(
            detect_lazy_truncation(
                Path::new("app/models.py"),
                "def f():\n    return 1",
                "def f():\n    # ...\n    return 2"
            )
            .is_some()
        );
        assert!(
            detect_lazy_truncation(
                Path::new("src/lib.rs"),
                orig,
                "fn f() {\n    let a = 1;\n    let b = 3;\n}"
            )
            .is_none()
        );
        // Valid TypeScript spread syntax must NOT be flagged.
        assert!(
            detect_lazy_truncation(
                Path::new("src/a.ts"),
                "const x = a;",
                "const x = { ...a, ok: true };"
            )
            .is_none()
        );
    }
}
