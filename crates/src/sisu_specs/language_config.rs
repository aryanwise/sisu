use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::sisu_specs::shards::FrameworkSpec;

/// Supported project languages (strictly 3 for now).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    Python,
    #[value(name = "typescript", alias = "ts")]
    TypeScript,
    Rust,
}

impl Language {
    /// Lowercase canonical identifier used in `.sisu/spec.toml` and shard IDs.
    pub fn slug(self) -> &'static str {
        match self {
            Self::Python => "python",
            Self::TypeScript => "typescript",
            Self::Rust => "rust",
        }
    }
}

impl fmt::Display for Language {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Python => write!(f, "Python"),
            Self::TypeScript => write!(f, "TypeScript"),
            Self::Rust => write!(f, "Rust"),
        }
    }
}

impl FromStr for Language {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "python" | "py" => Ok(Self::Python),
            "typescript" | "ts" => Ok(Self::TypeScript),
            "rust" | "rs" => Ok(Self::Rust),
            other => bail!(
                "unsupported language '{other}' (supported: python, typescript, rust)"
            ),
        }
    }
}

/// A single shell/process step executed when initializing a project environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitStep {
    pub description: String,
    pub program: String,
    pub args: Vec<String>,
}

impl fmt::Display for InitStep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.args.is_empty() {
            write!(f, "{} -> {}", self.description, self.program)
        } else {
            write!(
                f,
                "{} -> {} {}",
                self.description,
                self.program,
                self.args.join(" ")
            )
        }
    }
}

/// Output captured from running project initialization steps.
#[derive(Debug, Clone)]
pub struct InitReport {
    pub project_dir: PathBuf,
    pub isolated_env_dir: PathBuf,
    pub executed_steps: Vec<String>,
}

/// Summary of existing manifests, dependency files, and isolated environment
/// detected inside an already-created project directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvInspection {
    pub has_manifest: bool,
    pub has_isolated_env: bool,
    pub detected_dep_files: Vec<String>,
}

/// A declared dependency (potential framework + optional version) detected from a
/// project's manifest file (`requirements.txt`, `pyproject.toml`, `Cargo.toml`,
/// or `package.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedDependency {
    /// Normalized lowercase package/crate name (safe for shard lookup; no path separators).
    pub name: String,
    /// Optional version extracted from the manifest constraint (e.g. `"2.14.4"`, `"0.8.1"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Manifest file where the dependency was declared.
    pub source_file: String,
}

impl DetectedDependency {
    /// Convert this dependency to a [`FrameworkSpec`] when a version is present and valid.
    pub fn to_framework_spec(&self) -> Option<FrameworkSpec> {
        let ver = self.version.as_deref()?;
        FrameworkSpec::new(&self.name, ver).ok()
    }
}

/// Auto-detect a supported language (`Rust`, `TypeScript`, or `Python`) from
/// standard manifest or virtual environment files inside `project_dir`.
pub fn detect_language(project_dir: &Path) -> Option<Language> {
    if project_dir.join("Cargo.toml").exists() {
        return Some(Language::Rust);
    }
    if project_dir.join("tsconfig.json").exists() || project_dir.join("package.json").exists() {
        return Some(Language::TypeScript);
    }
    if project_dir.join("pyproject.toml").exists()
        || project_dir.join("requirements.txt").exists()
        || project_dir.join("setup.py").exists()
        || project_dir.join("Pipfile").exists()
        || project_dir.join(".venv").is_dir()
    {
        return Some(Language::Python);
    }
    None
}

/// Generically detect declared dependencies (and optional versions) from the
/// project's language manifests without hardcoding any specific framework:
/// - Python: `requirements.txt` and `pyproject.toml` (PEP 621 & Poetry)
/// - Rust: `Cargo.toml` (`[dependencies]` and `[workspace.dependencies]`)
/// - TypeScript: `package.json` (`dependencies` and `devDependencies`)
pub fn detect_dependencies(project_dir: &Path, language: Language) -> Vec<DetectedDependency> {
    let mut deps = Vec::new();
    match language {
        Language::Python => {
            parse_requirements_txt(&project_dir.join("requirements.txt"), &mut deps);
            parse_pyproject_toml(&project_dir.join("pyproject.toml"), &mut deps);
        }
        Language::Rust => {
            parse_cargo_toml(&project_dir.join("Cargo.toml"), &mut deps);
        }
        Language::TypeScript => {
            parse_package_json(&project_dir.join("package.json"), &mut deps);
        }
    }
    dedup_detected_dependencies(deps)
}

/// Language + optional framework/version + isolated environment & initialization specification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LanguageConfig {
    pub language: Language,
    /// Optional framework & normalized version (used to unpack only the matching
    /// knowledge shard into `.sisu/shards/`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub framework: Option<FrameworkSpec>,
    /// Relative directory name inside the project for the isolated environment
    /// (`.venv` for Python, `node_modules` for TypeScript, `target` for Rust).
    pub isolated_env_dir: PathBuf,
    /// Primary initialization / build tool (`pytest`, `npm`, `cargo`).
    pub init_tool: String,
    /// Command used to verify/test changes inside the isolated environment.
    pub test_command: Vec<String>,
    /// Optional custom ordered verification commands recorded in `.sisu/spec.toml`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_verify_cmds: Option<Vec<String>>,
}

impl LanguageConfig {
    pub fn new(language: Language) -> Self {
        match language {
            Language::Python => Self {
                language,
                framework: None,
                isolated_env_dir: PathBuf::from(".venv"),
                init_tool: "pytest".to_owned(),
                test_command: vec![
                    venv_bin_relative("pytest").to_string_lossy().into_owned(),
                ],
                custom_verify_cmds: None,
            },
            Language::TypeScript => Self {
                language,
                framework: None,
                isolated_env_dir: PathBuf::from("node_modules"),
                init_tool: "npm".to_owned(),
                test_command: vec!["npx".to_owned(), "tsc".to_owned(), "--noEmit".to_owned()],
                custom_verify_cmds: None,
            },
            Language::Rust => Self {
                language,
                framework: None,
                isolated_env_dir: PathBuf::from("target"),
                init_tool: "cargo".to_owned(),
                test_command: vec!["cargo".to_owned(), "test".to_owned()],
                custom_verify_cmds: None,
            },
        }
    }

    pub fn with_framework(mut self, framework: FrameworkSpec) -> Self {
        self.framework = Some(framework);
        self
    }

    pub fn with_optional_framework(mut self, framework: Option<FrameworkSpec>) -> Self {
        self.framework = framework;
        self
    }

    /// Override the ordered list of verification commands persisted in `.sisu/spec.toml`.
    pub fn with_verify_commands(mut self, cmds: Vec<String>) -> Self {
        let cleaned: Vec<String> = cmds
            .into_iter()
            .map(|c| c.trim().to_owned())
            .filter(|c| !c.is_empty())
            .collect();
        self.custom_verify_cmds = if cleaned.is_empty() {
            None
        } else {
            Some(cleaned)
        };
        self
    }

    /// Canonical shard ID for this language + framework/version, if a framework is selected.
    pub fn shard_id(&self) -> Option<String> {
        self.framework
            .as_ref()
            .map(|fw| fw.shard_id(self.language))
    }

    /// Detect declared dependencies from manifests inside `project_dir`.
    pub fn detect_dependencies(&self, project_dir: &Path) -> Vec<DetectedDependency> {
        detect_dependencies(project_dir, self.language)
    }

    /// Primary verification command recorded in `.sisu/spec.toml` (`verify_cmd`).
    pub fn verify_command(&self) -> &str {
        if let Some(first) = self
            .custom_verify_cmds
            .as_ref()
            .and_then(|cmds| cmds.first())
        {
            return first.as_str();
        }
        match self.language {
            Language::Python => "pytest -q",
            Language::TypeScript => "npx tsc --noEmit",
            Language::Rust => "cargo check --message-format=short",
        }
    }

    /// Ordered verification commands recorded in `.sisu/spec.toml` (`verify_cmds`).
    pub fn verify_commands(&self) -> Vec<String> {
        if let Some(custom) = &self.custom_verify_cmds {
            if !custom.is_empty() {
                return custom.clone();
            }
        }
        match self.language {
            Language::Python => vec!["pytest -q".to_owned()],
            Language::TypeScript => vec!["npx tsc --noEmit".to_owned()],
            Language::Rust => vec![
                "cargo check --message-format=short".to_owned(),
                "cargo test".to_owned(),
            ],
        }
    }

    /// Absolute path to this project's isolated environment directory.
    pub fn isolated_env_path(&self, project_dir: &Path) -> PathBuf {
        project_dir.join(&self.isolated_env_dir)
    }

    /// Environment variables that pin package resolution and execution to the
    /// project's isolated environment.
    pub fn env_vars(&self, project_dir: &Path) -> BTreeMap<String, String> {
        let mut vars = BTreeMap::new();
        let existing_path = std::env::var("PATH").unwrap_or_default();

        match self.language {
            Language::Python => {
                let venv_root = project_dir.join(&self.isolated_env_dir);
                let venv_bin = venv_bin_dir(&venv_root);
                vars.insert(
                    "VIRTUAL_ENV".to_owned(),
                    venv_root.to_string_lossy().into_owned(),
                );
                vars.insert("PIP_REQUIRE_VIRTUALENV".to_owned(), "1".to_owned());
                vars.insert("PYTHONDONTWRITEBYTECODE".to_owned(), "1".to_owned());
                vars.insert("PATH".to_owned(), prepend_path(&venv_bin, &existing_path));
            }
            Language::TypeScript => {
                let local_bin = project_dir.join("node_modules").join(".bin");
                vars.insert("PATH".to_owned(), prepend_path(&local_bin, &existing_path));
            }
            Language::Rust => {
                let target_dir = project_dir.join(&self.isolated_env_dir);
                vars.insert(
                    "CARGO_TARGET_DIR".to_owned(),
                    target_dir.to_string_lossy().into_owned(),
                );
            }
        }

        vars
    }

    /// Ordered initialization steps that create the project scaffold and its
    /// isolated environment.
    pub fn init_steps(&self, project_dir: &Path) -> Vec<InitStep> {
        match self.language {
            Language::Python => {
                let venv_root = project_dir.join(&self.isolated_env_dir);
                let pip = venv_bin_dir(&venv_root).join("pip");
                vec![
                    InitStep {
                        description: "Create isolated Python virtual environment (.venv)".to_owned(),
                        program: "python3".to_owned(),
                        args: vec![
                            "-m".to_owned(),
                            "venv".to_owned(),
                            self.isolated_env_dir.to_string_lossy().into_owned(),
                        ],
                    },
                    InitStep {
                        description: "Install pytest inside .venv".to_owned(),
                        program: pip.to_string_lossy().into_owned(),
                        args: vec!["install".to_owned(), "pytest".to_owned()],
                    },
                ]
            }
            Language::TypeScript => vec![
                InitStep {
                    description: "Initialize npm package.json".to_owned(),
                    program: "npm".to_owned(),
                    args: vec!["init".to_owned(), "-y".to_owned()],
                },
                InitStep {
                    description: "Install TypeScript toolchain locally in node_modules".to_owned(),
                    program: "npm".to_owned(),
                    args: vec![
                        "install".to_owned(),
                        "--save-dev".to_owned(),
                        "typescript".to_owned(),
                        "@types/node".to_owned(),
                    ],
                },
                InitStep {
                    description: "Generate tsconfig.json".to_owned(),
                    program: "npx".to_owned(),
                    args: vec!["tsc".to_owned(), "--init".to_owned()],
                },
            ],
            Language::Rust => vec![InitStep {
                description: "Initialize Rust crate with cargo".to_owned(),
                program: "cargo".to_owned(),
                args: vec!["init".to_owned(), "--vcs".to_owned(), "none".to_owned()],
            }],
        }
    }

    /// Prepare a `std::process::Command` scoped to `project_dir` and wired to
    /// the project's isolated environment variables.
    pub fn build_command(&self, project_dir: &Path, program: &str, args: &[&str]) -> Command {
        let mut cmd = Command::new(program);
        cmd.current_dir(project_dir);
        cmd.args(args);
        for (key, value) in self.env_vars(project_dir) {
            cmd.env(key, value);
        }
        cmd
    }

    /// Inspect an existing project directory for manifests, dependency files,
    /// and its isolated environment without modifying anything on disk.
    pub fn inspect_existing(&self, project_dir: &Path) -> EnvInspection {
        let candidate_files: &[&str] = match self.language {
            Language::Python => &[
                "pyproject.toml",
                "requirements.txt",
                "setup.py",
                "Pipfile",
                "poetry.lock",
                "uv.lock",
            ],
            Language::TypeScript => &[
                "package.json",
                "package-lock.json",
                "pnpm-lock.yaml",
                "yarn.lock",
                "tsconfig.json",
            ],
            Language::Rust => &["Cargo.toml", "Cargo.lock"],
        };

        let detected_dep_files: Vec<String> = candidate_files
            .iter()
            .filter(|name| project_dir.join(name).exists())
            .map(|name| (*name).to_owned())
            .collect();

        let has_manifest = match self.language {
            Language::Python => !detected_dep_files.is_empty(),
            Language::TypeScript => project_dir.join("package.json").exists(),
            Language::Rust => project_dir.join("Cargo.toml").exists(),
        };

        let has_isolated_env = self.isolated_env_path(project_dir).is_dir();

        EnvInspection {
            has_manifest,
            has_isolated_env,
            detected_dep_files,
        }
    }

    /// Execute project folder initialization and isolated environment creation.
    ///
    /// Safe to run on an already-created project: existing manifests and
    /// isolated environments/dependencies are preserved rather than overwritten.
    pub fn initialize_project(&self, project_dir: &Path) -> Result<InitReport> {
        std::fs::create_dir_all(project_dir).with_context(|| {
            format!(
                "failed to create project directory {}",
                project_dir.display()
            )
        })?;

        let mut executed_steps = Vec::new();
        let steps_to_run = self.resolve_init_steps(project_dir, &mut executed_steps);

        for step in steps_to_run {
            let arg_refs: Vec<&str> = step.args.iter().map(String::as_str).collect();
            // For Python's first step (`python3 -m venv .venv`), the venv does not exist yet.
            let mut cmd = if self.language == Language::Python && step.program == "python3" {
                let mut c = Command::new(&step.program);
                c.current_dir(project_dir);
                c.args(&arg_refs);
                c
            } else {
                self.build_command(project_dir, &step.program, &arg_refs)
            };

            let output: Output = cmd.output().with_context(|| {
                format!(
                    "failed to run init step '{}' ({})",
                    step.description, step.program
                )
            })?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                let stdout = String::from_utf8_lossy(&output.stdout);
                bail!(
                    "init step '{}' failed (exit {}):\nstdout: {}\nstderr: {}",
                    step.description,
                    output.status,
                    stdout.trim(),
                    stderr.trim()
                );
            }

            executed_steps.push(step.to_string());
        }

        // For Python projects, scaffold a minimal tests/ directory so pytest runs cleanly.
        if self.language == Language::Python {
            std::fs::create_dir_all(project_dir.join("tests"))?;
        }

        Ok(InitReport {
            project_dir: project_dir.to_path_buf(),
            isolated_env_dir: self.isolated_env_path(project_dir),
            executed_steps,
        })
    }

    fn resolve_init_steps(
        &self,
        project_dir: &Path,
        skipped_notes: &mut Vec<String>,
    ) -> Vec<InitStep> {
        match self.language {
            Language::Rust => {
                if project_dir.join("Cargo.toml").exists() {
                    skipped_notes
                        .push("Reuse existing Cargo.toml (skipped cargo init)".to_owned());
                    Vec::new()
                } else {
                    self.init_steps(project_dir)
                }
            }
            Language::TypeScript => {
                let has_pkg = project_dir.join("package.json").exists();
                let has_node_modules = project_dir.join("node_modules").is_dir();
                let has_tsconfig = project_dir.join("tsconfig.json").exists();

                if !has_pkg {
                    return self.init_steps(project_dir);
                }

                let mut steps = Vec::new();
                skipped_notes.push("Reuse existing package.json (skipped npm init)".to_owned());

                if has_node_modules {
                    skipped_notes.push("Reuse existing node_modules dependencies".to_owned());
                } else {
                    steps.push(InitStep {
                        description: "Install existing npm dependencies from package.json"
                            .to_owned(),
                        program: "npm".to_owned(),
                        args: vec!["install".to_owned()],
                    });
                }

                if has_tsconfig {
                    skipped_notes.push("Reuse existing tsconfig.json".to_owned());
                } else {
                    steps.push(InitStep {
                        description: "Generate tsconfig.json".to_owned(),
                        program: "npx".to_owned(),
                        args: vec!["tsc".to_owned(), "--init".to_owned()],
                    });
                }

                steps
            }
            Language::Python => {
                let venv_root = self.isolated_env_path(project_dir);
                let pip = venv_bin_dir(&venv_root).join("pip");
                let pytest_bin = venv_bin_dir(&venv_root)
                    .join(if cfg!(windows) { "pytest.exe" } else { "pytest" });

                let mut steps = Vec::new();
                if venv_root.is_dir() {
                    skipped_notes.push("Reuse existing Python .venv".to_owned());
                } else {
                    steps.push(InitStep {
                        description: "Create isolated Python virtual environment (.venv)"
                            .to_owned(),
                        program: "python3".to_owned(),
                        args: vec![
                            "-m".to_owned(),
                            "venv".to_owned(),
                            self.isolated_env_dir.to_string_lossy().into_owned(),
                        ],
                    });
                    if project_dir.join("requirements.txt").exists() {
                        steps.push(InitStep {
                            description: "Install existing requirements.txt inside .venv"
                                .to_owned(),
                            program: pip.to_string_lossy().into_owned(),
                            args: vec![
                                "install".to_owned(),
                                "-r".to_owned(),
                                "requirements.txt".to_owned(),
                            ],
                        });
                    }
                }

                if pytest_bin.exists() {
                    skipped_notes.push("Reuse existing pytest in .venv".to_owned());
                } else {
                    steps.push(InitStep {
                        description: "Install pytest inside .venv".to_owned(),
                        program: pip.to_string_lossy().into_owned(),
                        args: vec!["install".to_owned(), "pytest".to_owned()],
                    });
                }

                steps
            }
        }
    }
}

impl fmt::Display for LanguageConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.framework {
            Some(fw) => write!(
                f,
                "{} [{fw}] (init: {}, isolated env: {}, test: {})",
                self.language,
                self.init_tool,
                self.isolated_env_dir.display(),
                self.test_command.join(" ")
            ),
            None => write!(
                f,
                "{} (init: {}, isolated env: {}, test: {})",
                self.language,
                self.init_tool,
                self.isolated_env_dir.display(),
                self.test_command.join(" ")
            ),
        }
    }
}

fn venv_bin_dir(venv_root: &Path) -> PathBuf {
    if cfg!(windows) {
        venv_root.join("Scripts")
    } else {
        venv_root.join("bin")
    }
}

fn venv_bin_relative(binary: &str) -> PathBuf {
    venv_bin_dir(Path::new(".venv")).join(binary)
}

fn prepend_path(bin_dir: &Path, existing: &str) -> String {
    let sep = if cfg!(windows) { ";" } else { ":" };
    if existing.is_empty() {
        bin_dir.to_string_lossy().into_owned()
    } else {
        format!("{}{sep}{existing}", bin_dir.display())
    }
}

fn parse_requirements_txt(path: &Path, out: &mut Vec<DetectedDependency>) {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return;
    };
    for line in raw.lines() {
        if let Some(dep) = parse_pep508_requirement(line, "requirements.txt") {
            out.push(dep);
        }
    }
}

fn parse_pep508_requirement(raw_line: &str, source_file: &str) -> Option<DetectedDependency> {
    // Strip inline comments and environment markers (`; python_version >= "3.10"`).
    let no_comment = raw_line.split('#').next().unwrap_or("").trim();
    let no_marker = no_comment.split(';').next().unwrap_or("").trim();
    if no_marker.is_empty()
        || no_marker.starts_with('-')
        || no_marker.starts_with('.')
        || no_marker.starts_with('/')
        || no_marker.starts_with("http://")
        || no_marker.starts_with("https://")
        || no_marker.starts_with("git+")
    {
        return None;
    }

    // Handle PEP 508 direct URL syntax: `pkg @ https://...`
    let spec_part = no_marker.split(" @ ").next().unwrap_or(no_marker).trim();

    // Split package name (before extras `[...]` or any version comparator / whitespace).
    let name_end = spec_part
        .find(|c: char| matches!(c, '[' | '=' | '!' | '<' | '>' | '~' | '^') || c.is_whitespace())
        .unwrap_or(spec_part.len());
    let raw_name = spec_part[..name_end].trim();
    let name = normalize_dependency_name(raw_name)?;

    let mut rest = spec_part[name_end..].trim();
    if let Some(after_open) = rest.strip_prefix('[') {
        if let Some(close_idx) = after_open.find(']') {
            rest = after_open[close_idx + 1..].trim();
        }
    }

    let version = extract_primary_version(rest);
    Some(DetectedDependency {
        name,
        version,
        source_file: source_file.to_owned(),
    })
}

fn parse_pyproject_toml(path: &Path, out: &mut Vec<DetectedDependency>) {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return;
    };
    let Ok(doc) = toml::from_str::<toml::Value>(&raw) else {
        return;
    };

    // 1. PEP 621: [project].dependencies + [project.optional-dependencies]
    if let Some(project) = doc.get("project").and_then(toml::Value::as_table) {
        if let Some(deps) = project.get("dependencies").and_then(toml::Value::as_array) {
            for item in deps.iter().filter_map(toml::Value::as_str) {
                if let Some(dep) = parse_pep508_requirement(item, "pyproject.toml") {
                    out.push(dep);
                }
            }
        }
        if let Some(opt_table) = project
            .get("optional-dependencies")
            .and_then(toml::Value::as_table)
        {
            for group in opt_table.values().filter_map(toml::Value::as_array) {
                for item in group.iter().filter_map(toml::Value::as_str) {
                    if let Some(dep) = parse_pep508_requirement(item, "pyproject.toml") {
                        out.push(dep);
                    }
                }
            }
        }
    }

    // 2. Poetry: [tool.poetry.dependencies] and [tool.poetry.group.*.dependencies]
    if let Some(poetry) = doc
        .get("tool")
        .and_then(|t| t.get("poetry"))
        .and_then(toml::Value::as_table)
    {
        if let Some(deps) = poetry.get("dependencies").and_then(toml::Value::as_table) {
            collect_toml_dep_table(deps, "pyproject.toml", true, out);
        }
        if let Some(groups) = poetry.get("group").and_then(toml::Value::as_table) {
            for group in groups.values().filter_map(toml::Value::as_table) {
                if let Some(deps) = group.get("dependencies").and_then(toml::Value::as_table) {
                    collect_toml_dep_table(deps, "pyproject.toml", true, out);
                }
            }
        }
    }
}

fn parse_cargo_toml(path: &Path, out: &mut Vec<DetectedDependency>) {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return;
    };
    let Ok(doc) = toml::from_str::<toml::Value>(&raw) else {
        return;
    };

    if let Some(deps) = doc.get("dependencies").and_then(toml::Value::as_table) {
        collect_toml_dep_table(deps, "Cargo.toml", false, out);
    }
    if let Some(ws_deps) = doc
        .get("workspace")
        .and_then(|w| w.get("dependencies"))
        .and_then(toml::Value::as_table)
    {
        collect_toml_dep_table(ws_deps, "Cargo.toml", false, out);
    }
}

fn collect_toml_dep_table(
    table: &toml::map::Map<String, toml::Value>,
    source_file: &str,
    skip_python_runtime: bool,
    out: &mut Vec<DetectedDependency>,
) {
    for (key, value) in table {
        if skip_python_runtime && key.eq_ignore_ascii_case("python") {
            continue;
        }
        let (raw_name, raw_ver) = match value {
            toml::Value::String(v) => (key.as_str(), Some(v.as_str())),
            toml::Value::Table(tbl) => {
                let pkg_name = tbl
                    .get("package")
                    .and_then(toml::Value::as_str)
                    .unwrap_or(key.as_str());
                let ver = tbl.get("version").and_then(toml::Value::as_str);
                (pkg_name, ver)
            }
            _ => (key.as_str(), None),
        };
        if let Some(name) = normalize_dependency_name(raw_name) {
            out.push(DetectedDependency {
                name,
                version: raw_ver.and_then(extract_primary_version),
                source_file: source_file.to_owned(),
            });
        }
    }
}

fn parse_package_json(path: &Path, out: &mut Vec<DetectedDependency>) {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return;
    };
    let Ok(doc) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return;
    };

    for section in ["dependencies", "devDependencies"] {
        let Some(obj) = doc.get(section).and_then(serde_json::Value::as_object) else {
            continue;
        };
        for (raw_name, val) in obj {
            let Some(name) = normalize_dependency_name(raw_name) else {
                continue;
            };
            let version = val.as_str().and_then(extract_primary_version);
            out.push(DetectedDependency {
                name,
                version,
                source_file: "package.json".to_owned(),
            });
        }
    }
}

/// Normalize a dependency/package name from any ecosystem into a safe lowercase
/// framework identifier (e.g. `"@tanstack/react-query"` → `"tanstack-react-query"`,
/// `"Pydantic"` → `"pydantic"`).
fn normalize_dependency_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_start_matches('@');
    if trimmed.is_empty() || trimmed.contains("..") {
        return None;
    }
    let normalized: String = trimmed
        .chars()
        .map(|c| match c {
            '/' | '.' => '-',
            other => other.to_ascii_lowercase(),
        })
        .collect();

    let valid_start = normalized
        .as_bytes()
        .first()
        .is_some_and(|b| b.is_ascii_alphanumeric());
    let valid_chars = normalized
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if valid_start && valid_chars {
        Some(normalized)
    } else {
        None
    }
}

/// Extract the primary numeric version string from a dependency constraint
/// (`==2.14.4`, `>=2.14.0,<3`, `^0.168.0`, `~1.2`, `workspace:^1.4.2`, etc.).
/// Skips exclusion clauses (`!=...`) and wildcards (`*`, `latest`).
fn extract_primary_version(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "*" || trimmed.eq_ignore_ascii_case("latest") {
        return None;
    }

    for clause in trimmed.split([',', '|']) {
        let clause = clause.trim();
        if clause.is_empty() || clause.starts_with("!=") {
            continue;
        }
        // Handle npm prefixes like `workspace:^1.2.3` or `npm:pkg@^1.2.3`.
        let after_proto = if let Some((_, rhs)) = clause.rsplit_once('@') {
            rhs
        } else if let Some((_, rhs)) = clause.rsplit_once(':') {
            rhs
        } else {
            clause
        };
        let stripped = after_proto
            .trim()
            .trim_start_matches(|c: char| matches!(c, '=' | '>' | '<' | '~' | '^' | ' '))
            .trim_start_matches(['v', 'V']);

        let token: String = stripped
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-')
            .collect();
        let token = token.trim_end_matches('.');
        if !token.is_empty() && token.as_bytes()[0].is_ascii_digit() {
            return Some(token.to_owned());
        }
    }

    None
}

fn dedup_detected_dependencies(deps: Vec<DetectedDependency>) -> Vec<DetectedDependency> {
    let mut result: Vec<DetectedDependency> = Vec::new();
    for dep in deps {
        let key = dep.name.replace('-', "_");
        if let Some(existing) = result
            .iter_mut()
            .find(|item| item.name.replace('-', "_") == key)
        {
            if existing.version.is_none() && dep.version.is_some() {
                existing.version = dep.version;
                existing.source_file = dep.source_file;
            }
        } else {
            result.push(dep);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_three_supported_languages() {
        assert_eq!("python".parse::<Language>().unwrap(), Language::Python);
        assert_eq!("ts".parse::<Language>().unwrap(), Language::TypeScript);
        assert_eq!("rust".parse::<Language>().unwrap(), Language::Rust);
        assert!("go".parse::<Language>().is_err());
    }

    #[test]
    fn python_sets_isolated_venv_vars_and_pytest_steps() {
        let cfg = LanguageConfig::new(Language::Python);
        let dir = Path::new("/tmp/sample-py");
        let vars = cfg.env_vars(dir);

        assert_eq!(vars.get("VIRTUAL_ENV").unwrap(), "/tmp/sample-py/.venv");
        assert_eq!(vars.get("PIP_REQUIRE_VIRTUALENV").unwrap(), "1");
        assert!(vars.get("PATH").unwrap().starts_with("/tmp/sample-py/.venv/"));

        let steps = cfg.init_steps(dir);
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].program, "python3");
        assert!(steps[1].args.contains(&"pytest".to_owned()));
    }

    #[test]
    fn rust_and_typescript_configure_expected_init_tools() {
        let rust = LanguageConfig::new(Language::Rust);
        assert_eq!(rust.init_tool, "cargo");
        assert_eq!(rust.init_steps(Path::new("/tmp/rs"))[0].program, "cargo");

        let ts = LanguageConfig::new(Language::TypeScript);
        assert_eq!(ts.init_tool, "npm");
        assert_eq!(ts.init_steps(Path::new("/tmp/ts"))[0].program, "npm");
    }

    #[test]
    fn detects_existing_language_and_dependency_files() {
        let base = std::env::temp_dir().join(format!("sisu-detect-lang-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        let rs_dir = base.join("rs");
        std::fs::create_dir_all(rs_dir.join("target")).unwrap();
        std::fs::write(rs_dir.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        assert_eq!(detect_language(&rs_dir), Some(Language::Rust));
        let rs_env = LanguageConfig::new(Language::Rust).inspect_existing(&rs_dir);
        assert!(rs_env.has_manifest);
        assert!(rs_env.has_isolated_env);
        assert_eq!(rs_env.detected_dep_files, vec!["Cargo.toml"]);

        let ts_dir = base.join("ts");
        std::fs::create_dir_all(ts_dir.join("node_modules")).unwrap();
        std::fs::write(ts_dir.join("package.json"), "{}").unwrap();
        assert_eq!(detect_language(&ts_dir), Some(Language::TypeScript));
        let ts_env = LanguageConfig::new(Language::TypeScript).inspect_existing(&ts_dir);
        assert!(ts_env.has_manifest);
        assert!(ts_env.has_isolated_env);

        let py_dir = base.join("py");
        std::fs::create_dir_all(py_dir.join(".venv")).unwrap();
        std::fs::write(py_dir.join("requirements.txt"), "requests==2.32.0\n").unwrap();
        assert_eq!(detect_language(&py_dir), Some(Language::Python));
        let py_env = LanguageConfig::new(Language::Python).inspect_existing(&py_dir);
        assert!(py_env.has_manifest);
        assert!(py_env.has_isolated_env);
        assert_eq!(py_env.detected_dep_files, vec!["requirements.txt"]);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn detects_dependencies_from_requirements_pyproject_cargo_and_package_json() {
        let base = std::env::temp_dir().join(format!("sisu-detect-deps-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        // Python: requirements.txt + pyproject.toml (PEP 621 & Poetry)
        let py_dir = base.join("py");
        std::fs::create_dir_all(&py_dir).unwrap();
        std::fs::write(
            py_dir.join("requirements.txt"),
            "# comment\n-r base.txt\npydantic[email]>=2.14.4,<3.0; python_version >= \"3.10\"\nhttpx\n",
        )
        .unwrap();
        std::fs::write(
            py_dir.join("pyproject.toml"),
            r#"
[project]
dependencies = ["fastapi==0.115.6", "httpx~=0.27.2"]

[tool.poetry.dependencies]
python = "^3.11"
sqlmodel = { version = "^0.0.22", extras = ["async"] }
"#,
        )
        .unwrap();
        let py_deps = detect_dependencies(&py_dir, Language::Python);
        let find_py = |n: &str| py_deps.iter().find(|d| d.name == n).unwrap();
        assert_eq!(find_py("pydantic").version.as_deref(), Some("2.14.4"));
        assert_eq!(find_py("fastapi").version.as_deref(), Some("0.115.6"));
        assert_eq!(find_py("httpx").version.as_deref(), Some("0.27.2"));
        assert_eq!(find_py("sqlmodel").version.as_deref(), Some("0.0.22"));
        assert!(py_deps.iter().all(|d| d.name != "python"));

        // Rust: Cargo.toml
        let rs_dir = base.join("rs");
        std::fs::create_dir_all(&rs_dir).unwrap();
        std::fs::write(
            rs_dir.join("Cargo.toml"),
            r#"
[package]
name = "demo"
version = "0.1.0"

[dependencies]
axum = "0.8.1"
tokio = { version = "1.42.0", features = ["full"] }
my_serde = { package = "serde", version = "^1.0.210" }
local_helper = { path = "../helper" }
"#,
        )
        .unwrap();
        let rs_deps = detect_dependencies(&rs_dir, Language::Rust);
        let find_rs = |n: &str| rs_deps.iter().find(|d| d.name == n).unwrap();
        assert_eq!(find_rs("axum").version.as_deref(), Some("0.8.1"));
        assert_eq!(find_rs("tokio").version.as_deref(), Some("1.42.0"));
        assert_eq!(find_rs("serde").version.as_deref(), Some("1.0.210"));
        assert_eq!(find_rs("local_helper").version, None);

        // TypeScript: package.json
        let ts_dir = base.join("ts");
        std::fs::create_dir_all(&ts_dir).unwrap();
        std::fs::write(
            ts_dir.join("package.json"),
            r#"{
  "dependencies": {
    "three": "^0.168.0",
    "@tanstack/react-query": "~5.60.1"
  },
  "devDependencies": {
    "vitest": ">=2.1.4"
  }
}"#,
        )
        .unwrap();
        let ts_deps = detect_dependencies(&ts_dir, Language::TypeScript);
        let find_ts = |n: &str| ts_deps.iter().find(|d| d.name == n).unwrap();
        assert_eq!(find_ts("three").version.as_deref(), Some("0.168.0"));
        assert_eq!(
            find_ts("tanstack-react-query").version.as_deref(),
            Some("5.60.1")
        );
        assert_eq!(find_ts("vitest").version.as_deref(), Some("2.1.4"));

        let _ = std::fs::remove_dir_all(&base);
    }
}
