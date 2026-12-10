use std::fmt;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

const REQUIRED_GITIGNORE_ENTRIES: [&str; 2] = [".venv/", ".sisu/"];

/// Target directory on the local machine where a sisu project will live.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectLocation {
    /// Parent directory where the project folder will be created/opened.
    pub base_dir: PathBuf,
    /// Name of the project directory under `base_dir`.
    pub project_name: String,
}

impl ProjectLocation {
    /// Create and validate a new project location.
    ///
    /// Expands a leading `~` in `base_dir` to the user's home directory and
    /// rejects empty or unsafe `project_name` values (e.g. path separators or `..`).
    pub fn new(base_dir: impl Into<PathBuf>, project_name: impl Into<String>) -> Result<Self> {
        let base_dir = expand_tilde(&base_dir.into())?;
        let project_name = project_name.into().trim().to_owned();

        validate_project_name(&project_name)?;

        Ok(Self {
            base_dir,
            project_name,
        })
    }

    /// Full path to the project directory (`base_dir / project_name`).
    pub fn project_path(&self) -> PathBuf {
        self.base_dir.join(&self.project_name)
    }

    /// Create the project directory (and missing parent dirs) on disk if needed.
    pub fn ensure_exists(&self) -> Result<PathBuf> {
        let path = self.project_path();
        std::fs::create_dir_all(&path)?;
        Ok(path)
    }

    /// Resolve an existing project directory on disk into a `ProjectLocation`.
    pub fn from_existing_dir(project_dir: impl AsRef<Path>) -> Result<Self> {
        let expanded = expand_tilde(project_dir.as_ref())?;
        if !expanded.exists() {
            bail!("project directory does not exist: {}", expanded.display());
        }
        if !expanded.is_dir() {
            bail!(
                "project path is not a directory: {}",
                expanded.display()
            );
        }

        let canonical = std::fs::canonicalize(&expanded).with_context(|| {
            format!("failed to resolve project path {}", expanded.display())
        })?;

        let project_name = canonical
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "cannot determine project folder name from {}",
                    canonical.display()
                )
            })?
            .to_owned();
        let base_dir = canonical
            .parent()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "cannot determine parent directory for {}",
                    canonical.display()
                )
            })?
            .to_path_buf();

        Self::new(base_dir, project_name)
    }
}

/// Ensure `<project_dir>/.gitignore` includes `.venv/` and `.sisu/`.
///
/// - If `.gitignore` does not exist, creates it with only `.venv/` and `.sisu/`.
/// - If it already exists, preserves all existing lines and appends only whichever
///   of `.venv/` or `.sisu/` is missing.
pub fn ensure_minimal_gitignore(project_dir: &Path) -> Result<PathBuf> {
    let gitignore_path = project_dir.join(".gitignore");

    if !gitignore_path.exists() {
        let content = format!("{}\n", REQUIRED_GITIGNORE_ENTRIES.join("\n"));
        std::fs::write(&gitignore_path, content).with_context(|| {
            format!("failed to create {}", gitignore_path.display())
        })?;
        return Ok(gitignore_path);
    }

    let existing = std::fs::read_to_string(&gitignore_path).with_context(|| {
        format!("failed to read existing {}", gitignore_path.display())
    })?;

    let missing: Vec<&str> = REQUIRED_GITIGNORE_ENTRIES
        .iter()
        .copied()
        .filter(|entry| !existing.lines().any(|line| line.trim() == *entry))
        .collect();

    if missing.is_empty() {
        return Ok(gitignore_path);
    }

    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    for entry in missing {
        updated.push_str(entry);
        updated.push('\n');
    }

    std::fs::write(&gitignore_path, updated).with_context(|| {
        format!("failed to update {}", gitignore_path.display())
    })?;

    Ok(gitignore_path)
}

impl fmt::Display for ProjectLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} (base: {}, project: {})",
            self.project_path().display(),
            self.base_dir.display(),
            self.project_name
        )
    }
}

fn validate_project_name(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("project name cannot be empty");
    }

    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => bail!(
            "invalid project name '{name}': must be a single folder name without path separators or '..'"
        ),
    }
}

pub(crate) fn expand_tilde(path: &Path) -> Result<PathBuf> {
    let raw = path.to_string_lossy();
    if raw == "~" {
        return dirs::home_dir().ok_or_else(|| anyhow::anyhow!("could not resolve home directory"));
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        let home =
            dirs::home_dir().ok_or_else(|| anyhow::anyhow!("could not resolve home directory"))?;
        return Ok(home.join(rest));
    }
    Ok(path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_location_joins_paths() {
        let loc = ProjectLocation::new("/tmp/sisu-projects", "demo-app").unwrap();
        assert_eq!(loc.project_path(), PathBuf::from("/tmp/sisu-projects/demo-app"));
    }

    #[test]
    fn rejects_empty_or_traversal_project_names() {
        assert!(ProjectLocation::new("/tmp", "").is_err());
        assert!(ProjectLocation::new("/tmp", "   ").is_err());
        assert!(ProjectLocation::new("/tmp", "../escape").is_err());
        assert!(ProjectLocation::new("/tmp", "a/b").is_err());
    }

    #[test]
    fn creates_minimal_gitignore_with_only_venv_and_sisu() {
        let dir = std::env::temp_dir().join(format!(
            "sisu-gitignore-new-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let path = ensure_minimal_gitignore(&dir).unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content, ".venv/\n.sisu/\n");

        // Re-running is idempotent.
        ensure_minimal_gitignore(&dir).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), ".venv/\n.sisu/\n");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn appends_only_missing_entries_to_existing_gitignore() {
        let dir = std::env::temp_dir().join(format!(
            "sisu-gitignore-existing-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let gitignore = dir.join(".gitignore");
        std::fs::write(&gitignore, "*.log\n.venv/").unwrap();

        ensure_minimal_gitignore(&dir).unwrap();
        let content = std::fs::read_to_string(&gitignore).unwrap();
        assert_eq!(content, "*.log\n.venv/\n.sisu/\n");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
