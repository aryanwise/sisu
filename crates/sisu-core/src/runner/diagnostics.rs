use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Language family inferred from a parsed compiler or test diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiagnosticLanguage {
    Rust,
    Python,
    TypeScript,
    Unknown,
}

/// Package manager ecosystem for allowlisted dependency installation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackageEcosystem {
    Cargo,
    PythonUv,
    Npm,
}

/// A missing external dependency detected from compiler or runtime stderr/stdout.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MissingPackage {
    pub ecosystem: PackageEcosystem,
    pub package_name: String,
    pub import_name: String,
}

/// Structured diagnostic parsed from compiler/typechecker/test output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub language: DiagnosticLanguage,
    pub file: PathBuf,
    pub line: usize,
    pub column: Option<usize>,
    pub code: Option<String>,
    pub message: String,
    pub symbols: Vec<String>,
    pub raw_excerpt: String,
}

/// Parses compiler/test output (`stdout` + `stderr`) into structured diagnostics and
/// missing external package candidates.
pub fn parse_diagnostics(
    command: &str,
    stdout: &str,
    stderr: &str,
    workspace: &Path,
) -> (Vec<Diagnostic>, Vec<MissingPackage>) {
    let combined = combine_output(stdout, stderr);
    let lower_cmd = command.to_ascii_lowercase();

    let mut diagnostics = Vec::new();
    let mut missing = Vec::new();

    let try_rust = lower_cmd.contains("cargo")
        || lower_cmd.contains("rustc")
        || combined.contains("error[E")
        || combined.contains("--> ");
    let try_ts = lower_cmd.contains("tsc")
        || lower_cmd.contains("vitest")
        || lower_cmd.contains("typecheck")
        || combined.contains("error TS");
    let try_python = lower_cmd.contains("pytest")
        || lower_cmd.contains("python")
        || lower_cmd.contains("mypy")
        || combined.contains("Traceback (most recent call last)")
        || combined.contains("ModuleNotFoundError")
        || combined.contains("ImportError")
        || combined.contains("AttributeError")
        || combined.contains(".py:");

    if try_rust {
        let (mut d, mut m) = parse_rust_diagnostics(&combined, workspace);
        diagnostics.append(&mut d);
        missing.append(&mut m);
    }
    if try_ts {
        let (mut d, mut m) = parse_typescript_diagnostics(&combined, workspace);
        diagnostics.append(&mut d);
        missing.append(&mut m);
    }
    if try_python && diagnostics.is_empty() {
        let (mut d, mut m) = parse_python_diagnostics(&combined, workspace);
        diagnostics.append(&mut d);
        missing.append(&mut m);
    } else if try_python {
        // Still collect Python missing packages if mixed output occurs.
        let (_, mut m) = parse_python_diagnostics(&combined, workspace);
        missing.append(&mut m);
    }

    // Deduplicate missing packages preserving order.
    let mut unique_missing = Vec::new();
    for pkg in missing {
        if !unique_missing.contains(&pkg) {
            unique_missing.push(pkg);
        }
    }

    (diagnostics, unique_missing)
}

fn combine_output(stdout: &str, stderr: &str) -> String {
    match (stdout.trim().is_empty(), stderr.trim().is_empty()) {
        (true, true) => String::new(),
        (false, true) => stdout.to_string(),
        (true, false) => stderr.to_string(),
        (false, false) => format!("{stderr}\n{stdout}"),
    }
}

/// Parses Rust diagnostics from both `--error-format=json` and standard `rustc`/`cargo` output.
pub fn parse_rust_diagnostics(
    output: &str,
    workspace: &Path,
) -> (Vec<Diagnostic>, Vec<MissingPackage>) {
    let mut diagnostics = Vec::new();
    let mut missing = Vec::new();

    // 1. Check for JSON compiler messages first (rustc --error-format=json / cargo --message-format=json)
    for line in output.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let msg_obj = if val.get("reason").and_then(Value::as_str) == Some("compiler-message") {
            val.get("message")
        } else if val.get("level").is_some() && val.get("spans").is_some() {
            Some(&val)
        } else {
            None
        };

        let Some(msg_obj) = msg_obj else {
            continue;
        };
        if msg_obj.get("level").and_then(Value::as_str) != Some("error") {
            continue;
        }
        let message = msg_obj
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let code = msg_obj
            .pointer("/code/code")
            .and_then(Value::as_str)
            .map(str::to_string);
        let Some(primary) = msg_obj
            .get("spans")
            .and_then(Value::as_array)
            .and_then(|spans| {
                spans
                    .iter()
                    .find(|s| s["is_primary"] == true)
                    .or_else(|| spans.first())
            })
        else {
            continue;
        };
        let Some(file_raw) = primary.get("file_name").and_then(Value::as_str) else {
            continue;
        };
        let line_no = primary
            .get("line_start")
            .and_then(Value::as_u64)
            .unwrap_or(1) as usize;
        let col_no = primary
            .get("column_start")
            .and_then(Value::as_u64)
            .map(|c| c as usize);
        let rendered = msg_obj
            .get("rendered")
            .and_then(Value::as_str)
            .unwrap_or(&message)
            .trim()
            .to_string();

        let symbols = extract_backtick_symbols(&rendered);
        if let Some(pkg) =
            detect_rust_missing_crate(code.as_deref(), &message, &rendered, workspace)
        {
            missing.push(pkg);
        }
        diagnostics.push(Diagnostic {
            language: DiagnosticLanguage::Rust,
            file: normalize_workspace_path(file_raw, workspace),
            line: line_no,
            column: col_no,
            code,
            message,
            symbols,
            raw_excerpt: rendered,
        });
    }

    if !diagnostics.is_empty() {
        return (diagnostics, missing);
    }

    // 2. Standard text rustc/cargo output
    static ERR_RE: OnceLock<Regex> = OnceLock::new();
    static LOC_RE: OnceLock<Regex> = OnceLock::new();
    let err_re = ERR_RE.get_or_init(|| {
        Regex::new(r"^error(?:\[(E\d{4})\])?:\s*(.+)$").expect("valid rust error regex")
    });
    let loc_re = LOC_RE.get_or_init(|| {
        Regex::new(r"^\s*-->\s+(.+?):(\d+):(\d+)\s*$").expect("valid rust location regex")
    });

    let lines: Vec<&str> = output.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if let Some(caps) = err_re.captures(trimmed) {
            let code = caps.get(1).map(|m| m.as_str().to_string());
            let message = caps
                .get(2)
                .map(|m| m.as_str().trim().to_string())
                .unwrap_or_default();

            // Skip summary lines like `error: could not compile ...`
            if message.starts_with("could not compile ") || message.starts_with("aborting due to ")
            {
                i += 1;
                continue;
            }

            let mut block = vec![lines[i].to_string()];
            let mut location: Option<(PathBuf, usize, Option<usize>)> = None;

            let mut j = i + 1;
            while j < lines.len() {
                let next = lines[j];
                let next_trimmed = next.trim();
                if next_trimmed.starts_with("error[")
                    || next_trimmed.starts_with("error:")
                    || next_trimmed.starts_with("warning:")
                    || next_trimmed.starts_with("For more information")
                {
                    break;
                }
                if location.is_none()
                    && let Some(lcap) = loc_re.captures(next)
                {
                    let file_raw = lcap.get(1).unwrap().as_str();
                    let line_no = lcap.get(2).unwrap().as_str().parse::<usize>().unwrap_or(1);
                    let col_no = lcap.get(3).unwrap().as_str().parse::<usize>().ok();
                    location = Some((
                        normalize_workspace_path(file_raw, workspace),
                        line_no,
                        col_no,
                    ));
                }
                if !next_trimmed.is_empty() || !block.is_empty() {
                    block.push(next.to_string());
                }
                if block.len() >= 18 {
                    break;
                }
                j += 1;
            }

            let excerpt = block.join("\n").trim().to_string();
            if let Some(pkg) =
                detect_rust_missing_crate(code.as_deref(), &message, &excerpt, workspace)
            {
                missing.push(pkg);
            }

            if let Some((file, line_no, col_no)) = location {
                let symbols = extract_backtick_symbols(&excerpt);
                diagnostics.push(Diagnostic {
                    language: DiagnosticLanguage::Rust,
                    file,
                    line: line_no,
                    column: col_no,
                    code,
                    message,
                    symbols,
                    raw_excerpt: excerpt,
                });
            }
            i = j;
        } else {
            i += 1;
        }
    }

    (diagnostics, missing)
}

fn detect_rust_missing_crate(
    code: Option<&str>,
    message: &str,
    excerpt: &str,
    workspace: &Path,
) -> Option<MissingPackage> {
    static MISSING_CRATE_RE: OnceLock<Regex> = OnceLock::new();
    static UNDECLARED_RE: OnceLock<Regex> = OnceLock::new();
    static UNRESOLVED_IMPORT_RE: OnceLock<Regex> = OnceLock::new();

    let missing_re = MISSING_CRATE_RE.get_or_init(|| {
        Regex::new(r"maybe a missing crate `([A-Za-z][A-Za-z0-9_-]*)`").expect("valid regex")
    });
    let undeclared_re = UNDECLARED_RE.get_or_init(|| {
        Regex::new(r"(?:undeclared|unlinked) crate(?: or module)? `([A-Za-z][A-Za-z0-9_-]*)`")
            .expect("valid regex")
    });
    let unresolved_re = UNRESOLVED_IMPORT_RE.get_or_init(|| {
        Regex::new(r"unresolved import `([A-Za-z][A-Za-z0-9_-]*)(?:::[^`]*)?`")
            .expect("valid regex")
    });

    let candidate = missing_re
        .captures(excerpt)
        .or_else(|| undeclared_re.captures(excerpt))
        .or_else(|| {
            if matches!(code, Some("E0432" | "E0433"))
                || message.contains("unresolved import")
                || message.contains("undeclared crate")
            {
                unresolved_re.captures(message)
            } else {
                None
            }
        })
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())?;

    if matches!(
        candidate.as_str(),
        "std" | "core" | "alloc" | "proc_macro" | "test" | "crate" | "self" | "super"
    ) {
        return None;
    }

    // Do not suggest installing a crate if a local module file already exists.
    if workspace.join(format!("src/{candidate}.rs")).exists()
        || workspace.join(format!("src/{candidate}/mod.rs")).exists()
    {
        return None;
    }

    Some(MissingPackage {
        ecosystem: PackageEcosystem::Cargo,
        package_name: candidate.clone(),
        import_name: candidate,
    })
}

/// Parses TypeScript diagnostics (`tsc --noEmit` parenthesis and colon styles).
pub fn parse_typescript_diagnostics(
    output: &str,
    workspace: &Path,
) -> (Vec<Diagnostic>, Vec<MissingPackage>) {
    static TS_PAREN_RE: OnceLock<Regex> = OnceLock::new();
    static TS_COLON_RE: OnceLock<Regex> = OnceLock::new();
    static TS_MOD_RE: OnceLock<Regex> = OnceLock::new();

    let paren_re = TS_PAREN_RE.get_or_init(|| {
        Regex::new(r"^(.+?)\((\d+),(\d+)\):\s*error\s+(TS\d+):\s*(.+)$").expect("valid ts regex")
    });
    let colon_re = TS_COLON_RE.get_or_init(|| {
        Regex::new(r"^(.+?):(\d+):(\d+)\s*-\s*error\s+(TS\d+):\s*(.+)$").expect("valid ts regex")
    });
    let mod_re = TS_MOD_RE.get_or_init(|| {
        Regex::new(r"Cannot find module '([^']+)'").expect("valid ts module regex")
    });

    let mut diagnostics = Vec::new();
    let mut missing = Vec::new();
    let lines: Vec<&str> = output.lines().collect();

    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        let caps = paren_re
            .captures(trimmed)
            .or_else(|| colon_re.captures(trimmed));
        let Some(caps) = caps else {
            continue;
        };

        let file_raw = caps.get(1).unwrap().as_str().trim();
        let line_no = caps.get(2).unwrap().as_str().parse::<usize>().unwrap_or(1);
        let col_no = caps.get(3).unwrap().as_str().parse::<usize>().ok();
        let code = caps.get(4).unwrap().as_str().to_string();
        let message = caps.get(5).unwrap().as_str().trim().to_string();

        // Collect immediate indented continuation lines (e.g. `Did you mean ...?`)
        let mut excerpt_lines = vec![trimmed.to_string()];
        for next in lines.iter().skip(idx + 1) {
            if next.starts_with("  ") && !next.trim().is_empty() {
                excerpt_lines.push(next.trim_end().to_string());
            } else {
                break;
            }
        }
        let excerpt = excerpt_lines.join("\n");

        if code == "TS2307"
            && let Some(mcap) = mod_re.captures(&message)
        {
            let spec = mcap.get(1).unwrap().as_str();
            if let Some(pkg) = npm_package_from_specifier(spec) {
                missing.push(MissingPackage {
                    ecosystem: PackageEcosystem::Npm,
                    package_name: pkg,
                    import_name: spec.to_string(),
                });
            }
        }

        let symbols = extract_quoted_symbols(&excerpt);
        diagnostics.push(Diagnostic {
            language: DiagnosticLanguage::TypeScript,
            file: normalize_workspace_path(file_raw, workspace),
            line: line_no,
            column: col_no,
            code: Some(code),
            message,
            symbols,
            raw_excerpt: excerpt,
        });
    }

    (diagnostics, missing)
}

fn npm_package_from_specifier(spec: &str) -> Option<String> {
    if spec.starts_with('.') || spec.starts_with('/') || spec.starts_with("node:") {
        return None;
    }
    let root = if spec.starts_with('@') {
        let mut parts = spec.split('/');
        let scope = parts.next()?;
        let name = parts.next()?;
        format!("{scope}/{name}")
    } else {
        spec.split('/').next()?.to_string()
    };

    if matches!(
        root.as_str(),
        "fs" | "path"
            | "os"
            | "http"
            | "https"
            | "url"
            | "util"
            | "crypto"
            | "stream"
            | "events"
            | "child_process"
            | "buffer"
            | "assert"
            | "net"
            | "tls"
            | "zlib"
            | "timers"
            | "readline"
            | "process"
    ) {
        return None;
    }
    Some(root)
}

/// Parses Python diagnostics from `pytest`, `unittest`, and standard Python tracebacks.
pub fn parse_python_diagnostics(
    output: &str,
    workspace: &Path,
) -> (Vec<Diagnostic>, Vec<MissingPackage>) {
    static PY_TB_FRAME_RE: OnceLock<Regex> = OnceLock::new();
    static PYTEST_FRAME_RE: OnceLock<Regex> = OnceLock::new();
    static PY_ERR_LINE_RE: OnceLock<Regex> = OnceLock::new();
    static MOD_NOT_FOUND_RE: OnceLock<Regex> = OnceLock::new();

    let tb_frame_re = PY_TB_FRAME_RE.get_or_init(|| {
        Regex::new(r#"File "([^"]+\.py)", line (\d+)"#).expect("valid python traceback regex")
    });
    let pytest_frame_re = PYTEST_FRAME_RE.get_or_init(|| {
        Regex::new(r"^([^\s:]+\.py):(\d+):(?:\s*(.+))?$").expect("valid pytest frame regex")
    });
    let err_line_re = PY_ERR_LINE_RE.get_or_init(|| {
        Regex::new(r"^(?:E\s+)?([A-Za-z_][A-Za-z0-9_.]*(?:Error|Exception|Warning)):\s*(.+)$")
            .expect("valid python error regex")
    });
    let mod_not_found_re = MOD_NOT_FOUND_RE.get_or_init(|| {
        Regex::new(r"No module named '([^']+)'").expect("valid module not found regex")
    });

    let mut frames: Vec<(PathBuf, usize, String)> = Vec::new();
    let mut error_code: Option<String> = None;
    let mut error_message: Option<String> = None;
    let mut missing = Vec::new();

    for line in output.lines() {
        let trimmed = line.trim();

        if let Some(caps) = tb_frame_re.captures(trimmed) {
            let file = normalize_workspace_path(caps.get(1).unwrap().as_str(), workspace);
            let line_no = caps.get(2).unwrap().as_str().parse::<usize>().unwrap_or(1);
            frames.push((file, line_no, trimmed.to_string()));
        } else if let Some(caps) = pytest_frame_re.captures(trimmed) {
            let file_raw = caps.get(1).unwrap().as_str();
            let line_no = caps.get(2).unwrap().as_str().parse::<usize>().unwrap_or(1);
            let rest = caps.get(3).map(|m| m.as_str().trim()).unwrap_or("");
            let file = normalize_workspace_path(file_raw, workspace);
            frames.push((file, line_no, trimmed.to_string()));

            if let Some(ecaps) = err_line_re.captures(rest) {
                error_code = Some(ecaps.get(1).unwrap().as_str().to_string());
                error_message = Some(ecaps.get(2).unwrap().as_str().trim().to_string());
            }
        }

        if let Some(ecaps) = err_line_re.captures(trimmed) {
            let code = ecaps.get(1).unwrap().as_str().to_string();
            let msg = ecaps.get(2).unwrap().as_str().trim().to_string();
            if code == "ModuleNotFoundError"
                && let Some(mcap) = mod_not_found_re.captures(&msg)
            {
                let import_mod = mcap.get(1).unwrap().as_str();
                if let Some(pkg) = python_package_from_module(import_mod, workspace) {
                    missing.push(pkg);
                }
            }
            error_code = Some(code);
            error_message = Some(msg);
        }
    }

    let chosen_frame = select_best_python_frame(&frames, workspace);
    let mut diagnostics = Vec::new();

    if let (Some((file, line_no, _)), Some(msg)) = (chosen_frame, error_message) {
        let code_ref = error_code.as_deref().unwrap_or("PythonError");
        let mut symbols = extract_quoted_symbols(&msg);
        // Enrich with common Pydantic v1 -> v2 symbols if relevant to help local package sniffing.
        enrich_python_symbols(code_ref, &msg, &mut symbols);

        let excerpt = build_python_excerpt(output);
        diagnostics.push(Diagnostic {
            language: DiagnosticLanguage::Python,
            file,
            line: line_no,
            column: None,
            code: error_code,
            message: msg,
            symbols,
            raw_excerpt: excerpt,
        });
    }

    (diagnostics, missing)
}

fn select_best_python_frame(
    frames: &[(PathBuf, usize, String)],
    workspace: &Path,
) -> Option<(PathBuf, usize, String)> {
    let workspace_frames: Vec<&(PathBuf, usize, String)> = frames
        .iter()
        .filter(|(path, _, _)| is_workspace_python_file(path, workspace))
        .collect();

    if workspace_frames.is_empty() {
        return frames.last().cloned();
    }

    // Prefer the deepest non-test workspace source file (e.g. `app/models.py` over `tests/test_models.py`).
    if let Some(source_frame) = workspace_frames
        .iter()
        .rev()
        .find(|(path, _, _)| !looks_like_test_file(path))
    {
        return Some((*source_frame).clone());
    }

    workspace_frames.last().map(|f| (*f).clone())
}

fn is_workspace_python_file(rel_or_abs: &Path, workspace: &Path) -> bool {
    let s = rel_or_abs.to_string_lossy();
    if s.contains("site-packages")
        || s.contains("/.venv/")
        || s.starts_with(".venv/")
        || s.contains("/venv/")
        || s.starts_with("venv/")
        || s.starts_with("/usr/")
        || s.starts_with("/Library/")
        || s.starts_with("/opt/")
        || s.contains("<frozen")
    {
        return false;
    }
    if rel_or_abs.is_relative() {
        workspace.join(rel_or_abs).exists() || !s.starts_with("..")
    } else {
        rel_or_abs.starts_with(workspace)
    }
}

pub(crate) fn looks_like_test_file(path: &Path) -> bool {
    let s = path.to_string_lossy().replace('\\', "/");
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    s.starts_with("tests/")
        || s.contains("/tests/")
        || file_name.starts_with("test_")
        || file_name.ends_with("_test.py")
}

fn python_package_from_module(import_mod: &str, workspace: &Path) -> Option<MissingPackage> {
    let root = import_mod.split('.').next()?.trim();
    if root.is_empty() {
        return None;
    }
    // Skip local workspace modules/packages.
    if workspace.join(format!("{root}.py")).exists()
        || workspace.join(root).is_dir()
        || workspace.join(format!("src/{root}.py")).exists()
        || workspace.join(format!("src/{root}")).is_dir()
    {
        return None;
    }
    let package_name = match root {
        "yaml" => "pyyaml",
        "PIL" => "pillow",
        "cv2" => "opencv-python",
        "bs4" => "beautifulsoup4",
        "sklearn" => "scikit-learn",
        "dotenv" => "python-dotenv",
        "dateutil" => "python-dateutil",
        other => other,
    };
    Some(MissingPackage {
        ecosystem: PackageEcosystem::PythonUv,
        package_name: package_name.to_string(),
        import_name: import_mod.to_string(),
    })
}

fn enrich_python_symbols(code: &str, msg: &str, symbols: &mut Vec<String>) {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("pydantic")
        || lower.contains("model_dump")
        || lower.contains("field_validator")
        || lower.contains("has no attribute 'dict'")
        || lower.contains("has no attribute 'parse_obj'")
        || code.contains("Pydantic")
    {
        for sym in [
            "BaseModel",
            "model_dump",
            "model_validate",
            "field_validator",
            "ConfigDict",
        ] {
            if !symbols.iter().any(|s| s == sym) {
                symbols.push(sym.to_string());
            }
        }
    }
}

fn build_python_excerpt(output: &str) -> String {
    let lines: Vec<&str> = output
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    if lines.len() <= 20 {
        lines.join("\n")
    } else {
        lines[lines.len() - 20..].join("\n")
    }
}

/// Extracts backticked identifiers (typical of rustc errors) preserving order and uniqueness.
pub fn extract_backtick_symbols(text: &str) -> Vec<String> {
    static BT_RE: OnceLock<Regex> = OnceLock::new();
    let re = BT_RE.get_or_init(|| Regex::new(r"`([^`\n]{1,80})`").expect("valid backtick regex"));
    let mut symbols = Vec::new();
    for cap in re.captures_iter(text) {
        let raw = cap.get(1).unwrap().as_str().trim();
        add_clean_symbol(&mut symbols, raw);
    }
    symbols
}

/// Extracts single- or double-quoted identifiers (typical of Python and TypeScript errors).
pub fn extract_quoted_symbols(text: &str) -> Vec<String> {
    static QUOTE_RE: OnceLock<Regex> = OnceLock::new();
    let re = QUOTE_RE.get_or_init(|| {
        Regex::new(r#"'([^'\n]{1,80})'|"([^"\n]{1,80})""#).expect("valid quote regex")
    });
    let mut symbols = Vec::new();
    for cap in re.captures_iter(text) {
        let raw = cap
            .get(1)
            .or_else(|| cap.get(2))
            .map(|m| m.as_str().trim())
            .unwrap_or("");
        add_clean_symbol(&mut symbols, raw);
    }
    symbols
}

fn add_clean_symbol(symbols: &mut Vec<String>, raw: &str) {
    let cleaned = raw
        .trim_matches(|c: char| matches!(c, '&' | '*' | '\'' | '"' | '(' | ')'))
        .trim();
    if cleaned.is_empty()
        || cleaned.contains(' ')
        || cleaned.starts_with("./")
        || cleaned.starts_with("../")
    {
        return;
    }
    if !symbols.iter().any(|s| s == cleaned) {
        symbols.push(cleaned.to_string());
    }
    // Also include the trailing identifier for qualified paths like `acme_http::HttpClient`.
    if let Some(tail) = cleaned.rsplit("::").next()
        && tail != cleaned
        && !tail.is_empty()
        && !symbols.iter().any(|s| s == tail)
    {
        symbols.push(tail.to_string());
    }
}

fn normalize_workspace_path(raw: &str, workspace: &Path) -> PathBuf {
    let path = PathBuf::from(raw.trim());
    if let Ok(stripped) = path.strip_prefix(workspace) {
        return stripped.to_path_buf();
    }
    if let Ok(canon_ws) = workspace.canonicalize()
        && let Ok(canon_file) = path.canonicalize()
        && let Ok(stripped) = canon_file.strip_prefix(&canon_ws)
    {
        return stripped.to_path_buf();
    }
    let cleaned = raw
        .trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_string();
    PathBuf::from(cleaned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rust_method_and_missing_crate_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let stderr = r#"
error[E0599]: no method named `fetch_json` found for struct `HttpClient` in the current scope
 --> src/lib.rs:14:12
  |
14 |     client.fetch_json("https://example.com")
  |            ^^^^^^^^^^ method not found in `HttpClient`

error[E0432]: unresolved import `chrono`
 --> src/lib.rs:2:5
  |
2 | use chrono::Utc;
  |     ^^^^^^ maybe a missing crate `chrono`?
"#;
        let (diags, missing) = parse_diagnostics("cargo check", "", stderr, tmp.path());
        assert_eq!(diags.len(), 2);
        assert_eq!(diags[0].file, PathBuf::from("src/lib.rs"));
        assert_eq!(diags[0].line, 14);
        assert_eq!(diags[0].column, Some(12));
        assert_eq!(diags[0].code.as_deref(), Some("E0599"));
        assert!(diags[0].symbols.contains(&"fetch_json".to_string()));
        assert!(diags[0].symbols.contains(&"HttpClient".to_string()));
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].ecosystem, PackageEcosystem::Cargo);
        assert_eq!(missing[0].package_name, "chrono");
    }

    #[test]
    fn parses_pytest_pydantic_and_missing_module_errors() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("app")).unwrap();
        std::fs::write(tmp.path().join("app/models.py"), "x = 1\n").unwrap();
        let stdout = r#"
tests/test_models.py:9: in test_serialize
    assert serialize_user(u)["name"] == "Ada"
app/models.py:12: in serialize_user
    return user.dict()
E   AttributeError: 'User' object has no attribute 'dict'. Did you mean: 'model_dump'?
"#;
        let (diags, _) = parse_diagnostics("pytest", stdout, "", tmp.path());
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].file, PathBuf::from("app/models.py"));
        assert_eq!(diags[0].line, 12);
        assert_eq!(diags[0].code.as_deref(), Some("AttributeError"));
        assert!(diags[0].symbols.contains(&"model_dump".to_string()));

        let mod_err = "Traceback (most recent call last):\n  File \"app/models.py\", line 1, in <module>\n    import yaml\nModuleNotFoundError: No module named 'yaml'\n";
        let (_, missing) = parse_diagnostics("pytest", "", mod_err, tmp.path());
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].ecosystem, PackageEcosystem::PythonUv);
        assert_eq!(missing[0].package_name, "pyyaml");
    }

    #[test]
    fn parses_typescript_interface_and_missing_module_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let stderr = r#"
src/profile.ts(8,18): error TS2339: Property 'fullName' does not exist on type 'UserRecord'.
src/profile.ts:1:20 - error TS2307: Cannot find module 'zod' or its corresponding type declarations.
"#;
        let (diags, missing) = parse_diagnostics("tsc --noEmit", "", stderr, tmp.path());
        assert_eq!(diags.len(), 2);
        assert_eq!(diags[0].file, PathBuf::from("src/profile.ts"));
        assert_eq!(diags[0].line, 8);
        assert_eq!(diags[0].column, Some(18));
        assert_eq!(diags[0].code.as_deref(), Some("TS2339"));
        assert!(diags[0].symbols.contains(&"fullName".to_string()));
        assert!(diags[0].symbols.contains(&"UserRecord".to_string()));
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].ecosystem, PackageEcosystem::Npm);
        assert_eq!(missing[0].package_name, "zod");
    }
}
