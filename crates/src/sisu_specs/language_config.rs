use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};

/// Supported project languages (strictly 3 for now).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    Python,
    #[value(name = "typescript", alias = "ts")]
    TypeScript,
    Rust,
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

/// Language + isolated environment & initialization specification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LanguageConfig {
    pub language: Language,
    /// Relative directory name inside the project for the isolated environment
    /// (`.venv` for Python, `node_modules` for TypeScript, `target` for Rust).
    pub isolated_env_dir: PathBuf,
    /// Primary initialization / build tool (`pytest`, `npm`, `cargo`).
    pub init_tool: String,
    /// Command used to verify/test changes inside the isolated environment.
    pub test_command: Vec<String>,
}

impl LanguageConfig {
    pub fn new(language: Language) -> Self {
        match language {
            Language::Python => Self {
                language,
                isolated_env_dir: PathBuf::from(".venv"),
                init_tool: "pytest".to_owned(),
                test_command: vec![
                    venv_bin_relative("pytest").to_string_lossy().into_owned(),
                ],
            },
            Language::TypeScript => Self {
                language,
                isolated_env_dir: PathBuf::from("node_modules"),
                init_tool: "npm".to_owned(),
                test_command: vec!["npx".to_owned(), "tsc".to_owned(), "--noEmit".to_owned()],
            },
            Language::Rust => Self {
                language,
                isolated_env_dir: PathBuf::from("target"),
                init_tool: "cargo".to_owned(),
                test_command: vec!["cargo".to_owned(), "test".to_owned()],
            },
        }
    }

    /// Default verification command recorded in `.sisu/spec.toml`.
    pub fn verify_command(&self) -> &'static str {
        match self.language {
            Language::Python => "pytest -q",
            Language::TypeScript => "npx tsc --noEmit",
            Language::Rust => "cargo check --message-format=short",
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

    /// Execute project folder initialization and isolated environment creation.
    pub fn initialize_project(&self, project_dir: &Path) -> Result<InitReport> {
        std::fs::create_dir_all(project_dir).with_context(|| {
            format!(
                "failed to create project directory {}",
                project_dir.display()
            )
        })?;

        let mut executed_steps = Vec::new();
        for step in self.init_steps(project_dir) {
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
}

impl fmt::Display for LanguageConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} (init: {}, isolated env: {}, test: {})",
            self.language,
            self.init_tool,
            self.isolated_env_dir.display(),
            self.test_command.join(" ")
        )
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
}
