use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::StateError;
use super::config::{SisuConfig, detect_default_check_command};

const DEFAULT_AGENTS_MD: &str = r#"# AGENTS.md

Workspace rules enforced by Sisu during automated code repair.

## Project Guidelines
- Keep repairs minimal and strictly scoped to the failing diagnostic.
- Prefer updating call sites to match verified local package signatures.
- Let the package manager maintain dependency lockfiles.

## Do Not Touch
- `.env`
- `.env.*`
- `.sisu/`
- `.git/`
"#;

const DEFAULT_MILESTONES_MD: &str = r#"# Sisu Milestones

Mark the single active milestone with `[>]`, completed ones with `[x]`, and upcoming ones with `[ ]`.

- [>] M1: Fix active compiler and test failures
  - Done when: configured check command exits 0
"#;

/// Summary of files created or preserved by `init_workspace`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitReport {
    pub workspace: PathBuf,
    pub created: Vec<PathBuf>,
    pub skipped: Vec<PathBuf>,
}

/// Initializes a workspace with `AGENTS.md`, `.sisu/milestones.md`, `.sisu/logs.jsonl`,
/// and `.sisu/config.toml`.
///
/// Existing files are preserved unless `force` is `true`.
pub fn init_workspace(workspace: &Path, force: bool) -> Result<InitReport, StateError> {
    if !workspace.is_dir() {
        return Err(StateError::InvalidWorkspace(workspace.to_path_buf()));
    }

    let sisu_dir = workspace.join(".sisu");
    fs::create_dir_all(&sisu_dir).map_err(|source| StateError::Io {
        path: sisu_dir.clone(),
        source,
    })?;

    let cfg = SisuConfig {
        check_command: detect_default_check_command(workspace),
        ..SisuConfig::default()
    };

    let mut created = Vec::new();
    let mut skipped = Vec::new();

    for (rel, contents) in initial_files(&cfg) {
        let full_path = workspace.join(rel);
        if full_path.exists() && !force {
            skipped.push(PathBuf::from(rel));
            continue;
        }
        fs::write(&full_path, contents).map_err(|source| StateError::Io {
            path: full_path,
            source,
        })?;
        created.push(PathBuf::from(rel));
    }

    Ok(InitReport {
        workspace: workspace.to_path_buf(),
        created,
        skipped,
    })
}

pub(crate) fn initial_files(config: &SisuConfig) -> [(&'static str, String); 4] {
    [
        ("AGENTS.md", DEFAULT_AGENTS_MD.to_string()),
        (".sisu/milestones.md", DEFAULT_MILESTONES_MD.to_string()),
        (".sisu/logs.jsonl", String::new()),
        (".sisu/config.toml", config.to_toml_string()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initializes_all_required_files_idempotently() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(
            tmp.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\n",
        )
        .unwrap();

        let first = init_workspace(tmp.path(), false).unwrap();
        assert_eq!(first.created.len(), 4);
        assert!(first.skipped.is_empty());
        assert!(tmp.path().join("AGENTS.md").is_file());
        assert!(tmp.path().join(".sisu/milestones.md").is_file());
        assert!(tmp.path().join(".sisu/logs.jsonl").is_file());
        assert!(tmp.path().join(".sisu/config.toml").is_file());

        let cfg = SisuConfig::load(tmp.path()).unwrap();
        assert_eq!(cfg.check_command.as_deref(), Some("cargo check"));

        let second = init_workspace(tmp.path(), false).unwrap();
        assert!(second.created.is_empty());
        assert_eq!(second.skipped.len(), 4);
    }
}
