use std::fmt::{self, Display};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;

use serde::Serialize;
use thiserror::Error;

use crate::state::{SisuConfig, init::initial_files};

const SISU_IGNORE: &str = "# Sisu local state\n.sisu/history.txt\n.sisu/sessions/\n.sisu/checkpoints/\n.sisu/logs.jsonl\n.sisu/workspace.lock\n\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProjectTemplate {
    Rust,
    Python,
    TypeScript,
}

impl ProjectTemplate {
    /// The verifier resolved by the Sisu runner for a generated project.
    pub fn check_command(self) -> &'static str {
        match self {
            Self::Rust => "cargo test --offline",
            Self::Python => "python3 -m unittest discover -s tests",
            Self::TypeScript => "tsc --noEmit",
        }
    }

    fn files(self, name: &str) -> Vec<(&'static str, String)> {
        let (ignore, files): (&str, Vec<(&str, String)>) = match self {
            Self::Rust => (
                "/target/\n",
                vec![
                    (
                        "Cargo.toml",
                        format!(
                            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n"
                        ),
                    ),
                    ("src/lib.rs", RUST_STARTER.into()),
                ],
            ),
            Self::Python => (
                "__pycache__/\n*.py[cod]\n.venv/\n.pytest_cache/\n/dist/\n/build/\n",
                vec![
                    (
                        "pyproject.toml",
                        format!("[project]\nname = \"{name}\"\nversion = \"0.1.0\"\n"),
                    ),
                    ("app.py", PYTHON_STARTER.into()),
                    ("tests/test_app.py", PYTHON_TEST.into()),
                ],
            ),
            Self::TypeScript => (
                "/node_modules/\n/dist/\n*.tsbuildinfo\n",
                vec![
                    (
                        "package.json",
                        format!(
                            "{{\n  \"name\": \"{name}\",\n  \"version\": \"0.1.0\",\n  \"private\": true,\n  \"scripts\": {{\n    \"check\": \"tsc --noEmit\"\n  }},\n  \"devDependencies\": {{\n    \"typescript\": \"^5.0.0\"\n  }}\n}}\n"
                        ),
                    ),
                    ("tsconfig.json", TYPESCRIPT_CONFIG.into()),
                    ("src/index.ts", TYPESCRIPT_STARTER.into()),
                ],
            ),
        };
        let config = SisuConfig {
            check_command: Some(self.check_command().into()),
            ..SisuConfig::default()
        };
        files
            .into_iter()
            .chain(std::iter::once((
                ".gitignore",
                format!("{SISU_IGNORE}{ignore}"),
            )))
            .chain(initial_files(&config))
            .collect()
    }
}

impl Display for ProjectTemplate {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Rust => "rust",
            Self::Python => "python",
            Self::TypeScript => "typescript",
        })
    }
}

impl FromStr for ProjectTemplate {
    type Err = &'static str;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        match name.to_ascii_lowercase().as_str() {
            "rust" | "rust-lib" => Ok(Self::Rust),
            "python" | "py" => Ok(Self::Python),
            "typescript" | "ts" => Ok(Self::TypeScript),
            _ => Err("Choose one of rust, python, or typescript."),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct CreateReport {
    pub workspace: PathBuf,
    pub template: ProjectTemplate,
    pub check_command: String,
}

#[derive(Debug, Error)]
pub enum CreateError {
    #[error("Choose a new or empty project directory: {0}")]
    Occupied(PathBuf),
    #[error("Cannot prepare {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("Git is required to initialize project checkpoints: {0}")]
    GitUnavailable(String),
    #[error("Starter files were created at {path}, but Git initialization failed: {message}")]
    GitInit { path: PathBuf, message: String },
}

/// Creates the starter and Sisu settings, then initializes local Git for checkpoints.
/// The destination may be a new directory or an existing empty directory.
pub fn create_project(path: &Path, template: ProjectTemplate) -> Result<CreateReport, CreateError> {
    // Components remove trailing separators so symlink_metadata checks the leaf itself.
    let path: PathBuf = path.components().collect();
    let directory_exists = match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_dir() => {
            let mut entries = fs::read_dir(&path).map_err(|error| io_error(&path, error))?;
            if entries
                .next()
                .transpose()
                .map_err(|error| io_error(&path, error))?
                .is_some()
            {
                return Err(CreateError::Occupied(path));
            }
            true
        }
        Ok(_) => return Err(CreateError::Occupied(path)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(io_error(&path, error)),
    };

    git(&["--version"]).map_err(CreateError::GitUnavailable)?;
    if !directory_exists {
        fs::create_dir(&path).map_err(|error| io_error(&path, error))?;
    }
    let workspace = fs::canonicalize(&path).map_err(|error| io_error(&path, error))?;
    let files = template.files(&package_name(&workspace));
    if let Err(error) = write_starter(&workspace, files) {
        if !directory_exists {
            let _ = fs::remove_dir(&workspace);
        }
        return Err(error);
    }

    git_init(&workspace).map_err(|message| CreateError::GitInit {
        path: workspace.clone(),
        message,
    })?;
    Ok(CreateReport {
        workspace,
        template,
        check_command: template.check_command().into(),
    })
}

fn io_error(path: &Path, source: io::Error) -> CreateError {
    CreateError::Io {
        path: path.into(),
        source,
    }
}

fn package_name(path: &Path) -> String {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let slug: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .take(64)
        .collect();
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        "sisu-project".into()
    } else {
        format!("sisu-{slug}")
    }
}

fn write_starter(workspace: &Path, files: Vec<(&str, String)>) -> Result<(), CreateError> {
    let mut created_dirs = Vec::new();
    let mut created_files = Vec::new();
    let result = (|| {
        for (relative, content) in files {
            let path = workspace.join(relative);
            let parent = path.parent().expect("starter path has a parent");
            if parent != workspace && !created_dirs.iter().any(|dir| dir == parent) {
                fs::create_dir(parent).map_err(|error| io_error(parent, error))?;
                created_dirs.push(parent.to_path_buf());
            }
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .map_err(|error| io_error(&path, error))?;
            created_files.push(path.clone());
            file.write_all(content.as_bytes())
                .map_err(|error| io_error(&path, error))?;
        }
        Ok(())
    })();
    if result.is_err() {
        for path in created_files.into_iter().rev() {
            let _ = fs::remove_file(path);
        }
        for path in created_dirs.into_iter().rev() {
            let _ = fs::remove_dir(path);
        }
    }
    result
}

fn git(args: &[&str]) -> Result<(), String> {
    let output = Command::new("git")
        .args(args)
        .output()
        .map_err(|error| error.to_string())?;
    git_status(output)
}

fn git_init(workspace: &Path) -> Result<(), String> {
    let output = Command::new("git")
        .args(["init", "--quiet", "--template=", "--"])
        .arg(workspace)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .output()
        .map_err(|error| error.to_string())?;
    git_status(output)
}

fn git_status(output: std::process::Output) -> Result<(), String> {
    if output.status.success() {
        Ok(())
    } else {
        let detail = String::from_utf8_lossy(&output.stderr);
        let detail = detail.trim();
        Err(if detail.is_empty() {
            output.status.to_string()
        } else {
            detail.to_owned()
        })
    }
}

const RUST_STARTER: &str = r#"pub fn greet(name: &str) -> String {
    format!("Hello, {name}!")
}

#[cfg(test)]
mod tests {
    use super::greet;

    #[test]
    fn greets_by_name() {
        assert_eq!(greet("Sisu"), "Hello, Sisu!");
    }
}
"#;

const PYTHON_STARTER: &str = r#"def greet(name: str) -> str:
    return f"Hello, {name}!"
"#;

const PYTHON_TEST: &str = r#"import unittest

from app import greet


class GreetingTests(unittest.TestCase):
    def test_greets_by_name(self):
        self.assertEqual(greet("Sisu"), "Hello, Sisu!")
"#;

const TYPESCRIPT_CONFIG: &str = r#"{
  "compilerOptions": {
    "target": "ES2020",
    "strict": true,
    "noEmit": true
  },
  "include": ["src/**/*.ts"]
}
"#;

const TYPESCRIPT_STARTER: &str = r#"export function greet(name: string): string {
  return `Hello, ${name}!`;
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_each_template_with_its_verifier_and_empty_git_history() {
        let temp = tempfile::tempdir().unwrap();
        for (template, expected) in [
            (ProjectTemplate::Rust, "src/lib.rs"),
            (ProjectTemplate::Python, "tests/test_app.py"),
            (ProjectTemplate::TypeScript, "src/index.ts"),
        ] {
            let target = temp.path().join(template.to_string());
            if template == ProjectTemplate::Python {
                fs::create_dir(&target).unwrap();
            }
            let report = create_project(&target, template).unwrap();
            assert!(report.workspace.join(expected).is_file());
            assert!(report.workspace.join(".git/HEAD").is_file());
            assert!(
                !Command::new("git")
                    .args(["rev-parse", "--verify", "HEAD"])
                    .current_dir(&report.workspace)
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
            assert!(report.workspace.join("AGENTS.md").is_file());
            let config = SisuConfig::load(&report.workspace).unwrap();
            assert_eq!(config.check_command, Some(report.check_command));
            assert!(
                fs::read_to_string(report.workspace.join(".gitignore"))
                    .unwrap()
                    .contains(".sisu/workspace.lock")
            );
        }
    }

    #[test]
    fn refuses_occupied_or_file_destinations() {
        let temp = tempfile::tempdir().unwrap();
        let sentinel = temp.path().join("keep.txt");
        fs::write(&sentinel, "keep this").unwrap();
        for target in [temp.path(), &sentinel] {
            assert!(matches!(
                create_project(target, ProjectTemplate::Rust),
                Err(CreateError::Occupied(_))
            ));
        }
        assert_eq!(fs::read_to_string(sentinel).unwrap(), "keep this");
        assert!(!temp.path().join(".git").exists());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_destination_with_trailing_separator() {
        let temp = tempfile::tempdir().unwrap();
        let empty = temp.path().join("empty");
        fs::create_dir(&empty).unwrap();
        let symlink = temp.path().join("link");
        std::os::unix::fs::symlink(&empty, &symlink).unwrap();
        let with_slash = PathBuf::from(format!("{}/", symlink.display()));
        assert!(matches!(
            create_project(&with_slash, ProjectTemplate::TypeScript),
            Err(CreateError::Occupied(_))
        ));
        assert_eq!(fs::read_dir(&empty).unwrap().count(), 0);
    }
}
