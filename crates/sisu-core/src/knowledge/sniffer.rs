use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::runner::{Diagnostic, DiagnosticLanguage};

const MAX_FILES_PER_SOURCE: usize = 80;
const MAX_FILE_BYTES: usize = 256 * 1024;
const MAX_SYMBOLS_RETURNED: usize = 12;

/// A single verified API signature, type definition, or doc snippet sniffed from local files or packages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolKnowledge {
    pub symbol: String,
    /// Origin label such as `"project:src/types.ts"`, `"cargo:acme_http-0.4.2"`,
    /// `"venv:pydantic"`, or `"node_modules:acme-sdk"`.
    pub source_origin: String,
    /// Exact declaration signature or compact type/interface definition.
    pub signature: String,
    /// Optional concise doc comment or docstring snippet (1-3 lines).
    pub doc_snippet: Option<String>,
}

/// Configurable local package search roots (defaults to standard Cargo/venv/node_modules paths).
#[derive(Debug, Clone, Default)]
pub struct SnifferPaths {
    /// Override or extra Cargo registry source root (defaults to `$CARGO_HOME/registry/src` or `~/.cargo/registry/src`).
    pub cargo_registry_src: Option<PathBuf>,
    /// Override or extra Python `site-packages` directory (defaults to `<workspace>/.venv/lib/python*/site-packages`).
    pub python_site_packages: Option<PathBuf>,
    /// Override or extra `node_modules` directory (defaults to `<workspace>/node_modules`).
    pub node_modules: Option<PathBuf>,
}

impl SnifferPaths {
    fn resolve_cargo_registry(&self) -> Option<PathBuf> {
        if let Some(p) = &self.cargo_registry_src {
            return p.is_dir().then(|| p.clone());
        }
        if let Ok(cargo_home) = std::env::var("CARGO_HOME") {
            let candidate = PathBuf::from(cargo_home).join("registry/src");
            if candidate.is_dir() {
                return Some(candidate);
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            let candidate = PathBuf::from(home).join(".cargo/registry/src");
            if candidate.is_dir() {
                return Some(candidate);
            }
        }
        None
    }

    fn resolve_python_site_packages(&self, workspace: &Path) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Some(p) = &self.python_site_packages
            && p.is_dir()
        {
            dirs.push(p.clone());
        }
        for venv in [".venv", "venv"] {
            let lib_dir = workspace.join(venv).join("lib");
            if let Ok(entries) = fs::read_dir(&lib_dir) {
                for entry in entries.flatten() {
                    let sp = entry.path().join("site-packages");
                    if sp.is_dir() && !dirs.contains(&sp) {
                        dirs.push(sp);
                    }
                }
            }
            // Also support flat `.venv/Lib/site-packages` (Windows/custom layouts).
            let flat_sp = workspace.join(venv).join("Lib/site-packages");
            if flat_sp.is_dir() && !dirs.contains(&flat_sp) {
                dirs.push(flat_sp);
            }
        }
        dirs
    }

    fn resolve_node_modules(&self, workspace: &Path) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Some(p) = &self.node_modules
            && p.is_dir()
        {
            dirs.push(p.clone());
        }
        let local = workspace.join("node_modules");
        if local.is_dir() && !dirs.contains(&local) {
            dirs.push(local);
        }
        dirs
    }
}

/// Sniffs ground-truth API signatures, type definitions, and concise doc snippets for failing
/// symbols from workspace project files and locally installed packages
/// (`~/.cargo/registry/src/`, `.venv`, `node_modules`).
pub fn sniff_symbols(
    workspace: &Path,
    diagnostic: &Diagnostic,
    imports: &[String],
    paths: &SnifferPaths,
) -> Vec<SymbolKnowledge> {
    let mut results = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();

    let target_symbols = collect_target_symbols(diagnostic, imports);
    let imported_packages = extract_imported_packages(diagnostic.language, imports);

    match diagnostic.language {
        DiagnosticLanguage::Rust => {
            sniff_rust_project(
                workspace,
                &diagnostic.file,
                &target_symbols,
                &mut results,
                &mut seen_keys,
            );
            sniff_rust_crates(
                workspace,
                &imported_packages,
                &target_symbols,
                paths,
                &mut results,
                &mut seen_keys,
            );
        }
        DiagnosticLanguage::Python => {
            sniff_python_project(
                workspace,
                &diagnostic.file,
                &target_symbols,
                &mut results,
                &mut seen_keys,
            );
            sniff_python_venv(
                workspace,
                &imported_packages,
                &target_symbols,
                paths,
                &mut results,
                &mut seen_keys,
            );
        }
        DiagnosticLanguage::TypeScript => {
            sniff_ts_project(
                workspace,
                &diagnostic.file,
                &target_symbols,
                &mut results,
                &mut seen_keys,
            );
            sniff_node_modules(
                workspace,
                &imported_packages,
                &target_symbols,
                paths,
                &mut results,
                &mut seen_keys,
            );
        }
        DiagnosticLanguage::Unknown => {
            sniff_rust_project(
                workspace,
                &diagnostic.file,
                &target_symbols,
                &mut results,
                &mut seen_keys,
            );
            sniff_python_project(
                workspace,
                &diagnostic.file,
                &target_symbols,
                &mut results,
                &mut seen_keys,
            );
            sniff_ts_project(
                workspace,
                &diagnostic.file,
                &target_symbols,
                &mut results,
                &mut seen_keys,
            );
        }
    }

    results.truncate(MAX_SYMBOLS_RETURNED);
    results
}

fn collect_target_symbols(diagnostic: &Diagnostic, imports: &[String]) -> Vec<String> {
    let mut syms = Vec::new();
    for sym in &diagnostic.symbols {
        push_sym(&mut syms, sym);
    }
    // Also collect explicitly named imported symbols (e.g. `import { UserRecord } from ...` or `use pkg::HttpClient`).
    for imp in imports {
        for token in extract_imported_identifiers(imp) {
            push_sym(&mut syms, &token);
        }
    }
    syms
}

fn push_sym(list: &mut Vec<String>, candidate: &str) {
    let clean = candidate.trim();
    if clean.len() < 2
        || matches!(
            clean,
            "use" | "pub" | "from" | "import" | "type" | "as" | "std" | "crate" | "self" | "super"
        )
    {
        return;
    }
    if !list.iter().any(|s| s == clean) {
        list.push(clean.to_string());
    }
}

fn extract_imported_identifiers(import_stmt: &str) -> Vec<String> {
    static IDENT_RE: OnceLock<Regex> = OnceLock::new();
    let re = IDENT_RE.get_or_init(|| Regex::new(r"\b([A-Za-z_][A-Za-z0-9_]*)\b").unwrap());
    // Strip string literals like `'acme-sdk'` before picking identifier tokens.
    let without_strings = strip_quoted_literals(import_stmt);
    re.captures_iter(&without_strings)
        .filter_map(|c| c.get(1).map(|m| m.as_str().to_string()))
        .collect()
}

fn strip_quoted_literals(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut quote: Option<char> = None;
    for ch in input.chars() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
        } else if ch == '\'' || ch == '"' {
            quote = Some(ch);
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

fn extract_imported_packages(lang: DiagnosticLanguage, imports: &[String]) -> Vec<String> {
    let mut pkgs = Vec::new();
    match lang {
        DiagnosticLanguage::Rust => {
            static USE_RE: OnceLock<Regex> = OnceLock::new();
            let re = USE_RE
                .get_or_init(|| Regex::new(r"\buse\s+(?:::)?([A-Za-z_][A-Za-z0-9_]*)").unwrap());
            for imp in imports {
                if let Some(cap) = re.captures(imp) {
                    let pkg = cap.get(1).unwrap().as_str();
                    if !matches!(pkg, "std" | "core" | "alloc" | "crate" | "self" | "super")
                        && !pkgs.iter().any(|p| p == pkg)
                    {
                        pkgs.push(pkg.to_string());
                    }
                }
            }
        }
        DiagnosticLanguage::Python => {
            static PY_FROM_RE: OnceLock<Regex> = OnceLock::new();
            static PY_IMP_RE: OnceLock<Regex> = OnceLock::new();
            let from_re = PY_FROM_RE
                .get_or_init(|| Regex::new(r"^\s*from\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap());
            let imp_re = PY_IMP_RE
                .get_or_init(|| Regex::new(r"^\s*import\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap());
            for imp in imports {
                if let Some(cap) = from_re.captures(imp).or_else(|| imp_re.captures(imp)) {
                    let pkg = cap.get(1).unwrap().as_str();
                    if pkg != "__future__" && !pkgs.iter().any(|p| p == pkg) {
                        pkgs.push(pkg.to_string());
                    }
                }
            }
        }
        DiagnosticLanguage::TypeScript => {
            static TS_FROM_RE: OnceLock<Regex> = OnceLock::new();
            let re = TS_FROM_RE.get_or_init(|| Regex::new(r#"from\s+['"]([^'"]+)['"]"#).unwrap());
            for imp in imports {
                if let Some(cap) = re.captures(imp) {
                    let spec = cap.get(1).unwrap().as_str();
                    if !spec.starts_with('.') && !spec.starts_with('/') {
                        let root = if spec.starts_with('@') {
                            let mut parts = spec.split('/');
                            match (parts.next(), parts.next()) {
                                (Some(a), Some(b)) => format!("{a}/{b}"),
                                _ => spec.to_string(),
                            }
                        } else {
                            spec.split('/').next().unwrap_or(spec).to_string()
                        };
                        if !pkgs.iter().any(|p| p == &root) {
                            pkgs.push(root);
                        }
                    }
                }
            }
        }
        DiagnosticLanguage::Unknown => {}
    }
    pkgs
}

fn push_knowledge(
    results: &mut Vec<SymbolKnowledge>,
    seen: &mut HashSet<String>,
    item: SymbolKnowledge,
) {
    let key = format!(
        "{}::{}::{}",
        item.source_origin, item.symbol, item.signature
    );
    if seen.insert(key) {
        results.push(item);
    }
}

// ---------------------------------------------------------------------------
// Rust Sniffing (project files + Cargo.toml path deps + ~/.cargo/registry/src)
// ---------------------------------------------------------------------------

fn sniff_rust_project(
    workspace: &Path,
    failing_file: &Path,
    symbols: &[String],
    results: &mut Vec<SymbolKnowledge>,
    seen: &mut HashSet<String>,
) {
    let mut scanned = 0usize;
    for entry in WalkDir::new(workspace)
        .max_depth(6)
        .into_iter()
        .filter_entry(|e| !is_ignored_dir(e.file_name().to_str().unwrap_or("")))
        .flatten()
    {
        if scanned >= MAX_FILES_PER_SOURCE {
            break;
        }
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") || !path.is_file() {
            continue;
        }
        let rel = path.strip_prefix(workspace).unwrap_or(path);
        if rel == failing_file {
            continue;
        }
        scanned += 1;
        if let Some(content) = read_bounded(path) {
            let origin = format!("project:{}", rel.display());
            extract_rust_definitions(&content, &origin, symbols, results, seen);
        }
    }
}

fn sniff_rust_crates(
    workspace: &Path,
    imported_crates: &[String],
    symbols: &[String],
    paths: &SnifferPaths,
    results: &mut Vec<SymbolKnowledge>,
    seen: &mut HashSet<String>,
) {
    let mut crate_names: Vec<String> = imported_crates.to_vec();
    let cargo_toml_path = workspace.join("Cargo.toml");
    let mut path_dep_dirs: Vec<(String, PathBuf)> = Vec::new();

    if let Some(cargo_toml) = read_bounded(&cargo_toml_path) {
        let (deps, local_paths) = parse_cargo_toml_deps(&cargo_toml, workspace);
        for dep in deps {
            if !crate_names
                .iter()
                .any(|c| c == &dep || c.replace('-', "_") == dep.replace('-', "_"))
            {
                crate_names.push(dep);
            }
        }
        path_dep_dirs = local_paths;
    }

    // 1. Check workspace path dependencies first (e.g. `acme_http = { path = "vendor/acme_http" }`).
    for (dep_name, dep_dir) in &path_dep_dirs {
        let matches_import = imported_crates.is_empty()
            || imported_crates
                .iter()
                .any(|c| c.replace('-', "_") == dep_name.replace('-', "_"));
        if !matches_import {
            continue;
        }
        scan_rust_crate_dir(
            dep_dir,
            &format!("crate:{dep_name}"),
            symbols,
            results,
            seen,
        );
    }

    // 2. Check `~/.cargo/registry/src/*/<crate>-<ver>/src/`.
    let Some(registry_root) = paths.resolve_cargo_registry() else {
        return;
    };

    let mut candidate_dirs: Vec<(String, PathBuf)> = Vec::new();
    // Support both `~/.cargo/registry/src/index.crates.io-.../<crate>-<ver>` and direct `<registry>/<crate>-<ver>`.
    if let Ok(entries) = fs::read_dir(&registry_root) {
        for entry in entries.flatten() {
            let p = entry.path();
            if !p.is_dir() {
                continue;
            }
            let dir_name = entry.file_name().to_string_lossy().to_string();
            if matches_crate_dir(&dir_name, &crate_names) {
                candidate_dirs.push((dir_name, p));
            } else if let Ok(sub_entries) = fs::read_dir(&p) {
                for sub in sub_entries.flatten() {
                    let sp = sub.path();
                    if sp.is_dir() {
                        let sub_name = sub.file_name().to_string_lossy().to_string();
                        if matches_crate_dir(&sub_name, &crate_names) {
                            candidate_dirs.push((sub_name, sp));
                        }
                    }
                }
            }
        }
    }

    // Prefer highest version folder lexicographically when multiple versions exist.
    candidate_dirs.sort_by(|a, b| b.0.cmp(&a.0));
    for (crate_ver, dir) in candidate_dirs.into_iter().take(6) {
        scan_rust_crate_dir(&dir, &format!("cargo:{crate_ver}"), symbols, results, seen);
    }
}

fn scan_rust_crate_dir(
    crate_dir: &Path,
    origin: &str,
    symbols: &[String],
    results: &mut Vec<SymbolKnowledge>,
    seen: &mut HashSet<String>,
) {
    let src_dir = crate_dir.join("src");
    let root = if src_dir.is_dir() {
        src_dir
    } else {
        crate_dir.to_path_buf()
    };
    let mut scanned = 0usize;
    for entry in WalkDir::new(&root).max_depth(5).into_iter().flatten() {
        if scanned >= MAX_FILES_PER_SOURCE {
            break;
        }
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") || !path.is_file() {
            continue;
        }
        scanned += 1;
        if let Some(content) = read_bounded(path) {
            extract_rust_definitions(&content, origin, symbols, results, seen);
        }
    }
}

fn matches_crate_dir(dir_name: &str, crate_names: &[String]) -> bool {
    let dir_norm = dir_name.replace('-', "_");
    crate_names.iter().any(|c| {
        let norm = c.replace('-', "_");
        dir_norm == norm || dir_norm.starts_with(&format!("{norm}_"))
    })
}

fn parse_cargo_toml_deps(content: &str, workspace: &Path) -> (Vec<String>, Vec<(String, PathBuf)>) {
    static PATH_DEP_RE: OnceLock<Regex> = OnceLock::new();
    let path_re = PATH_DEP_RE.get_or_init(|| Regex::new(r#"path\s*=\s*"([^"]+)""#).unwrap());

    let mut deps = Vec::new();
    let mut path_deps = Vec::new();
    let mut in_deps = false;

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            let section = trimmed.to_ascii_lowercase();
            in_deps = section == "[dependencies]" || section == "[dev-dependencies]";
            continue;
        }
        if !in_deps || trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((name, rhs)) = trimmed.split_once('=') {
            let pkg = name.trim().trim_matches('"').to_string();
            if !pkg.is_empty() {
                deps.push(pkg.clone());
                if let Some(cap) = path_re.captures(rhs) {
                    let rel = cap.get(1).unwrap().as_str();
                    let full = workspace.join(rel);
                    if full.is_dir() {
                        path_deps.push((pkg, full));
                    }
                }
            }
        }
    }

    (deps, path_deps)
}

fn extract_rust_definitions(
    content: &str,
    origin: &str,
    symbols: &[String],
    results: &mut Vec<SymbolKnowledge>,
    seen: &mut HashSet<String>,
) {
    let lines: Vec<&str> = content.lines().collect();
    let mut i = 0;

    while i < lines.len() {
        let trimmed = lines[i].trim();

        // 1. `pub struct/enum/trait/type/fn <Name>`
        if let Some((kind, name)) = parse_rust_item_header(trimmed)
            && matches_any_symbol(&name, symbols)
        {
            let doc = collect_preceding_rust_docs(&lines, i);
            let sig =
                collect_rust_signature(&lines, i, matches!(kind, "struct" | "enum" | "trait"));
            push_knowledge(
                results,
                seen,
                SymbolKnowledge {
                    symbol: name,
                    source_origin: origin.to_string(),
                    signature: sig,
                    doc_snippet: doc,
                },
            );
        }

        // 2. `impl ... <TypeName>` -> extract ALL `pub fn` methods inside that impl block!
        if let Some(impl_target) = parse_rust_impl_target(trimmed)
            && matches_any_symbol(&impl_target, symbols)
        {
            let mut brace_depth = brace_delta(lines[i]);
            let mut j = i + 1;
            while j < lines.len() && brace_depth > 0 {
                let inner = lines[j].trim();
                if let Some((kind, fn_name)) = parse_rust_item_header(inner)
                    && kind == "fn"
                {
                    let doc = collect_preceding_rust_docs(&lines, j);
                    let sig = collect_rust_signature(&lines, j, false);
                    push_knowledge(
                        results,
                        seen,
                        SymbolKnowledge {
                            symbol: format!("{impl_target}::{fn_name}"),
                            source_origin: origin.to_string(),
                            signature: sig,
                            doc_snippet: doc,
                        },
                    );
                }
                brace_depth += brace_delta(lines[j]);
                j += 1;
            }
            i = j;
            continue;
        }

        i += 1;
    }
}

fn parse_rust_item_header(trimmed: &str) -> Option<(&'static str, String)> {
    static ITEM_RE: OnceLock<Regex> = OnceLock::new();
    let re = ITEM_RE.get_or_init(|| {
        Regex::new(
            r"^(?:pub(?:\([^)]*\))?\s+)?(?:async\s+|const\s+|unsafe\s+)*(struct|enum|trait|type|fn)\s+([A-Za-z_][A-Za-z0-9_]*)",
        )
        .unwrap()
    });
    let caps = re.captures(trimmed)?;
    let kind = match caps.get(1)?.as_str() {
        "struct" => "struct",
        "enum" => "enum",
        "trait" => "trait",
        "type" => "type",
        "fn" => "fn",
        _ => return None,
    };
    Some((kind, caps.get(2)?.as_str().to_string()))
}

fn parse_rust_impl_target(trimmed: &str) -> Option<String> {
    static IMPL_RE: OnceLock<Regex> = OnceLock::new();
    let re = IMPL_RE.get_or_init(|| {
        Regex::new(r"^impl(?:<[^>]*>)?\s+(?:[A-Za-z0-9_:]+\s+for\s+)?([A-Za-z_][A-Za-z0-9_]*)")
            .unwrap()
    });
    let caps = re.captures(trimmed)?;
    Some(caps.get(1)?.as_str().to_string())
}

fn collect_preceding_rust_docs(lines: &[&str], idx: usize) -> Option<String> {
    let mut docs = Vec::new();
    let mut j = idx;
    while j > 0 {
        j -= 1;
        let t = lines[j].trim();
        if let Some(doc) = t.strip_prefix("///") {
            docs.push(doc.trim().to_string());
        } else if t.starts_with("#[") {
            continue;
        } else {
            break;
        }
        if docs.len() >= 3 {
            break;
        }
    }
    if docs.is_empty() {
        return None;
    }
    docs.reverse();
    Some(docs.join(" "))
}

fn collect_rust_signature(lines: &[&str], start: usize, include_short_body: bool) -> String {
    let mut out = Vec::new();
    let max_lines = if include_short_body { 12 } else { 5 };
    let mut depth = 0i32;

    for &line in lines.iter().skip(start).take(max_lines) {
        let trimmed = line.trim_end();
        if !include_short_body {
            if let Some(brace_pos) = trimmed.find('{') {
                let before = trimmed[..brace_pos].trim_end();
                if !before.is_empty() {
                    out.push(before.to_string());
                }
                break;
            }
            out.push(trimmed.to_string());
            if trimmed.ends_with(';') {
                break;
            }
        } else {
            out.push(trimmed.to_string());
            depth += brace_delta(trimmed);
            if depth <= 0 && (trimmed.contains('}') || trimmed.ends_with(';')) {
                break;
            }
        }
    }
    out.join("\n").trim().to_string()
}

fn brace_delta(line: &str) -> i32 {
    let mut delta = 0;
    for ch in line.chars() {
        if ch == '{' {
            delta += 1;
        } else if ch == '}' {
            delta -= 1;
        }
    }
    delta
}

// ---------------------------------------------------------------------------
// Python Sniffing (project files + .venv site-packages)
// ---------------------------------------------------------------------------

fn sniff_python_project(
    workspace: &Path,
    failing_file: &Path,
    symbols: &[String],
    results: &mut Vec<SymbolKnowledge>,
    seen: &mut HashSet<String>,
) {
    let mut scanned = 0usize;
    for entry in WalkDir::new(workspace)
        .max_depth(6)
        .into_iter()
        .filter_entry(|e| !is_ignored_dir(e.file_name().to_str().unwrap_or("")))
        .flatten()
    {
        if scanned >= MAX_FILES_PER_SOURCE {
            break;
        }
        let path = entry.path();
        let ext = path.extension().and_then(|e| e.to_str());
        if !matches!(ext, Some("py" | "pyi")) || !path.is_file() {
            continue;
        }
        let rel = path.strip_prefix(workspace).unwrap_or(path);
        if rel == failing_file {
            continue;
        }
        scanned += 1;
        if let Some(content) = read_bounded(path) {
            let origin = format!("project:{}", rel.display());
            extract_python_definitions(&content, &origin, symbols, results, seen);
        }
    }
}

fn sniff_python_venv(
    workspace: &Path,
    imported_packages: &[String],
    symbols: &[String],
    paths: &SnifferPaths,
    results: &mut Vec<SymbolKnowledge>,
    seen: &mut HashSet<String>,
) {
    let site_dirs = paths.resolve_python_site_packages(workspace);
    for sp in site_dirs {
        for pkg in imported_packages {
            let pkg_dir = sp.join(pkg);
            let pkg_file = sp.join(format!("{pkg}.py"));
            let origin = format!("venv:{pkg}");

            if pkg_file.is_file()
                && let Some(content) = read_bounded(&pkg_file)
            {
                extract_python_definitions(&content, &origin, symbols, results, seen);
            } else if pkg_dir.is_dir() {
                let mut scanned = 0usize;
                for entry in WalkDir::new(&pkg_dir).max_depth(3).into_iter().flatten() {
                    if scanned >= MAX_FILES_PER_SOURCE {
                        break;
                    }
                    let path = entry.path();
                    let ext = path.extension().and_then(|e| e.to_str());
                    if !matches!(ext, Some("py" | "pyi")) || !path.is_file() {
                        continue;
                    }
                    scanned += 1;
                    if let Some(content) = read_bounded(path) {
                        extract_python_definitions(&content, &origin, symbols, results, seen);
                    }
                }
            }
        }
    }
}

fn extract_python_definitions(
    content: &str,
    origin: &str,
    symbols: &[String],
    results: &mut Vec<SymbolKnowledge>,
    seen: &mut HashSet<String>,
) {
    static CLASS_RE: OnceLock<Regex> = OnceLock::new();
    static DEF_RE: OnceLock<Regex> = OnceLock::new();
    let class_re =
        CLASS_RE.get_or_init(|| Regex::new(r"^(\s*)class\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap());
    let def_re = DEF_RE.get_or_init(|| {
        Regex::new(r"^(\s*)(?:async\s+)?def\s+([A-Za-z_][A-Za-z0-9_]*)\s*\(").unwrap()
    });

    let lines: Vec<&str> = content.lines().collect();
    let mut current_class: Option<(usize, String)> = None;

    for (idx, line) in lines.iter().enumerate() {
        let indent = line.len() - line.trim_start().len();
        if let Some((class_indent, _)) = &current_class
            && !line.trim().is_empty()
            && indent <= *class_indent
        {
            current_class = None;
        }

        if let Some(caps) = class_re.captures(line) {
            let class_name = caps.get(2).unwrap().as_str().to_string();
            current_class = Some((indent, class_name.clone()));
            if matches_any_symbol(&class_name, symbols) {
                let sig = collect_python_header(&lines, idx);
                let doc = collect_python_docstring(&lines, idx + 1);
                push_knowledge(
                    results,
                    seen,
                    SymbolKnowledge {
                        symbol: class_name,
                        source_origin: origin.to_string(),
                        signature: sig,
                        doc_snippet: doc,
                    },
                );
            }
            continue;
        }

        if let Some(caps) = def_re.captures(line) {
            let fn_name = caps.get(2).unwrap().as_str().to_string();
            if fn_name.starts_with('_') && !matches_any_symbol(&fn_name, symbols) {
                continue;
            }
            let class_matches = current_class
                .as_ref()
                .is_some_and(|(_, cname)| matches_any_symbol(cname, symbols));
            if matches_any_symbol(&fn_name, symbols) || class_matches {
                let full_sym = match &current_class {
                    Some((_, cname)) => format!("{cname}.{fn_name}"),
                    None => fn_name,
                };
                let sig = collect_python_header(&lines, idx);
                let doc = collect_python_docstring(&lines, idx + 1);
                push_knowledge(
                    results,
                    seen,
                    SymbolKnowledge {
                        symbol: full_sym,
                        source_origin: origin.to_string(),
                        signature: sig,
                        doc_snippet: doc,
                    },
                );
            }
        }
    }
}

fn collect_python_header(lines: &[&str], start: usize) -> String {
    let mut out = Vec::new();
    for &line in lines.iter().skip(start).take(4) {
        let trimmed = line.trim();
        out.push(trimmed.to_string());
        if trimmed.ends_with(':') {
            break;
        }
    }
    out.join(" ")
}

fn collect_python_docstring(lines: &[&str], start: usize) -> Option<String> {
    let first = lines.get(start)?.trim();
    let delim = if first.starts_with("\"\"\"") {
        "\"\"\""
    } else if first.starts_with("'''") {
        "'''"
    } else {
        return None;
    };

    let after = &first[3..];
    if let Some(end_pos) = after.find(delim) {
        let text = after[..end_pos].trim();
        return (!text.is_empty()).then(|| text.to_string());
    }

    let mut parts = Vec::new();
    if !after.trim().is_empty() {
        parts.push(after.trim().to_string());
    }
    for &line in lines.iter().skip(start + 1).take(3) {
        let trimmed = line.trim();
        if let Some(end_pos) = trimmed.find(delim) {
            let before = trimmed[..end_pos].trim();
            if !before.is_empty() {
                parts.push(before.to_string());
            }
            break;
        }
        if !trimmed.is_empty() {
            parts.push(trimmed.to_string());
        }
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

// ---------------------------------------------------------------------------
// TypeScript Sniffing (project files + node_modules .d.ts)
// ---------------------------------------------------------------------------

fn sniff_ts_project(
    workspace: &Path,
    failing_file: &Path,
    symbols: &[String],
    results: &mut Vec<SymbolKnowledge>,
    seen: &mut HashSet<String>,
) {
    let mut scanned = 0usize;
    for entry in WalkDir::new(workspace)
        .max_depth(6)
        .into_iter()
        .filter_entry(|e| !is_ignored_dir(e.file_name().to_str().unwrap_or("")))
        .flatten()
    {
        if scanned >= MAX_FILES_PER_SOURCE {
            break;
        }
        let path = entry.path();
        let ext = path.extension().and_then(|e| e.to_str());
        if !matches!(ext, Some("ts" | "tsx" | "mts" | "cts")) || !path.is_file() {
            continue;
        }
        let rel = path.strip_prefix(workspace).unwrap_or(path);
        if rel == failing_file {
            continue;
        }
        scanned += 1;
        if let Some(content) = read_bounded(path) {
            let origin = format!("project:{}", rel.display());
            extract_ts_definitions(&content, &origin, symbols, results, seen);
        }
    }
}

fn sniff_node_modules(
    workspace: &Path,
    imported_packages: &[String],
    symbols: &[String],
    paths: &SnifferPaths,
    results: &mut Vec<SymbolKnowledge>,
    seen: &mut HashSet<String>,
) {
    let nm_dirs = paths.resolve_node_modules(workspace);
    for nm in nm_dirs {
        for pkg in imported_packages {
            let candidates = [nm.join(pkg), nm.join("@types").join(pkg)];
            for pkg_dir in candidates {
                if !pkg_dir.is_dir() {
                    continue;
                }
                let origin = format!("node_modules:{pkg}");
                let mut scanned = 0usize;
                for entry in WalkDir::new(&pkg_dir).max_depth(4).into_iter().flatten() {
                    if scanned >= MAX_FILES_PER_SOURCE {
                        break;
                    }
                    let path = entry.path();
                    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    if !path.is_file() || (!name.ends_with(".d.ts") && !name.ends_with(".ts")) {
                        continue;
                    }
                    scanned += 1;
                    if let Some(content) = read_bounded(path) {
                        extract_ts_definitions(&content, &origin, symbols, results, seen);
                    }
                }
            }
        }
    }
}

fn extract_ts_definitions(
    content: &str,
    origin: &str,
    symbols: &[String],
    results: &mut Vec<SymbolKnowledge>,
    seen: &mut HashSet<String>,
) {
    static TS_DECL_RE: OnceLock<Regex> = OnceLock::new();
    let re = TS_DECL_RE.get_or_init(|| {
        Regex::new(
            r"^(?:export\s+)?(?:default\s+)?(?:declare\s+)?(interface|type|function|class|enum)\s+([A-Za-z_$][A-Za-z0-9_$]*)",
        )
        .unwrap()
    });

    let lines: Vec<&str> = content.lines().collect();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        let Some(caps) = re.captures(trimmed) else {
            continue;
        };
        let kind = caps.get(1).unwrap().as_str();
        let name = caps.get(2).unwrap().as_str().to_string();
        if !matches_any_symbol(&name, symbols) {
            continue;
        }
        let doc = collect_preceding_jsdoc(&lines, idx);
        let sig = collect_ts_signature(&lines, idx, matches!(kind, "interface" | "type" | "enum"));
        push_knowledge(
            results,
            seen,
            SymbolKnowledge {
                symbol: name,
                source_origin: origin.to_string(),
                signature: sig,
                doc_snippet: doc,
            },
        );
    }
}

fn collect_preceding_jsdoc(lines: &[&str], idx: usize) -> Option<String> {
    if idx == 0 {
        return None;
    }
    let prev = lines[idx - 1].trim();
    if prev.starts_with("//") {
        return Some(prev.trim_start_matches('/').trim().to_string());
    }
    if !prev.ends_with("*/") {
        return None;
    }
    let mut parts = Vec::new();
    let mut j = idx;
    while j > 0 {
        j -= 1;
        let t = lines[j].trim();
        let cleaned = t
            .trim_start_matches("/**")
            .trim_start_matches("/*")
            .trim_end_matches("*/")
            .trim_start_matches('*')
            .trim();
        if !cleaned.is_empty() {
            parts.push(cleaned.to_string());
        }
        if t.starts_with("/*") || parts.len() >= 3 {
            break;
        }
    }
    if parts.is_empty() {
        return None;
    }
    parts.reverse();
    Some(parts.join(" "))
}

fn collect_ts_signature(lines: &[&str], start: usize, include_block: bool) -> String {
    let mut out = Vec::new();
    let max_lines = if include_block { 14 } else { 4 };
    let mut depth = 0i32;

    for &line in lines.iter().skip(start).take(max_lines) {
        let trimmed = line.trim_end();
        if !include_block {
            if let Some(brace_pos) = trimmed.find('{') {
                let before = trimmed[..brace_pos].trim_end();
                if !before.is_empty() {
                    out.push(before.to_string());
                }
                break;
            }
            out.push(trimmed.to_string());
            if trimmed.ends_with(';') {
                break;
            }
        } else {
            out.push(trimmed.to_string());
            depth += brace_delta(trimmed);
            if depth <= 0 && (trimmed.contains('}') || trimmed.ends_with(';')) {
                break;
            }
        }
    }
    out.join("\n").trim().to_string()
}

fn matches_any_symbol(name: &str, symbols: &[String]) -> bool {
    symbols.iter().any(|s| {
        s == name || s.rsplit("::").next() == Some(name) || s.rsplit('.').next() == Some(name)
    })
}

fn is_ignored_dir(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | ".sisu"
            | "target"
            | "node_modules"
            | ".venv"
            | "venv"
            | "__pycache__"
            | "dist"
            | "build"
    )
}

fn read_bounded(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if meta.len() as usize > MAX_FILE_BYTES {
        return None;
    }
    fs::read_to_string(path).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs_rust_crate_impl_methods_from_cargo_registry() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("project");
        let reg = tmp
            .path()
            .join("cargo-src/index.crates.io-test/acme_http-0.4.2/src");
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::create_dir_all(&reg).unwrap();

        fs::write(
            reg.join("lib.rs"),
            r#"
/// Simple HTTP client.
pub struct HttpClient {
    base_url: String,
}

impl HttpClient {
    /// Fetches JSON with an explicit timeout in milliseconds.
    pub fn get_json(&self, url: &str, timeout_ms: u64) -> Result<String, &'static str> {
        Ok(format!("{url}:{timeout_ms}"))
    }
}
"#,
        )
        .unwrap();

        let diag = Diagnostic {
            language: DiagnosticLanguage::Rust,
            file: PathBuf::from("src/lib.rs"),
            line: 5,
            column: Some(12),
            code: Some("E0599".into()),
            message: "no method named `fetch_json` found for struct `HttpClient`".into(),
            symbols: vec!["fetch_json".into(), "HttpClient".into()],
            raw_excerpt: String::new(),
        };
        let imports = vec!["use acme_http::HttpClient;".to_string()];
        let paths = SnifferPaths {
            cargo_registry_src: Some(tmp.path().join("cargo-src")),
            ..Default::default()
        };

        let found = sniff_symbols(&ws, &diag, &imports, &paths);
        assert!(found.iter().any(|k| k.symbol == "HttpClient::get_json"
            && k.signature.contains("timeout_ms: u64")
            && k.doc_snippet.as_deref().unwrap_or("").contains("timeout")));
    }

    #[test]
    fn sniffs_typescript_interface_from_node_modules() {
        let tmp = tempfile::tempdir().unwrap();
        let sdk = tmp.path().join("node_modules/acme-sdk");
        fs::create_dir_all(&sdk).unwrap();
        fs::write(
            sdk.join("index.d.ts"),
            r#"
/** Canonical user record returned by Acme SDK. */
export interface UserRecord {
  id: number;
  displayName: string;
  email: string;
}
"#,
        )
        .unwrap();

        let diag = Diagnostic {
            language: DiagnosticLanguage::TypeScript,
            file: PathBuf::from("src/profile.ts"),
            line: 6,
            column: Some(10),
            code: Some("TS2339".into()),
            message: "Property 'fullName' does not exist on type 'UserRecord'.".into(),
            symbols: vec!["fullName".into(), "UserRecord".into()],
            raw_excerpt: String::new(),
        };
        let imports = vec!["import type { UserRecord } from 'acme-sdk';".to_string()];

        let found = sniff_symbols(tmp.path(), &diag, &imports, &SnifferPaths::default());
        assert!(found.iter().any(|k| k.symbol == "UserRecord"
            && k.source_origin == "node_modules:acme-sdk"
            && k.signature.contains("displayName: string")));
    }
}
