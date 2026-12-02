use std::path::Path;
use std::process::Command;

use serde::{Deserialize, Serialize};

use super::RunnerError;
use crate::state::now_ms;

/// Record of a non-destructive Git checkpoint created prior to editing files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitCheckpoint {
    /// Custom ref name under `refs/sisu/checkpoints/...`.
    pub ref_name: String,
    /// Full 40-char Git commit SHA capturing the workspace snapshot.
    pub commit_sha: String,
    /// Human-readable checkpoint label.
    pub label: String,
}

/// Outcome of requesting a Git checkpoint before patching.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CheckpointOutcome {
    Created(GitCheckpoint),
    NotAGitRepository,
}

/// Returns `true` if `workspace` is inside a Git work tree.
pub fn is_git_repository(workspace: &Path) -> bool {
    Command::new("git")
        .args(["rev-parse", "--is-inside-work-tree"])
        .current_dir(workspace)
        .output()
        .map(|out| out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "true")
        .unwrap_or(false)
}

/// Creates a non-destructive Git checkpoint commit capturing the current working tree
/// (tracked and untracked non-ignored files) without modifying `HEAD`, the active branch,
/// or the user's real Git index.
///
/// The snapshot commit is anchored at `refs/sisu/checkpoints/<timestamp>-<label>`.
pub fn create_checkpoint(workspace: &Path, label: &str) -> Result<CheckpointOutcome, RunnerError> {
    if !is_git_repository(workspace) {
        return Ok(CheckpointOutcome::NotAGitRepository);
    }

    let sanitized_label: String = label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .take(48)
        .collect();
    let sanitized_label = if sanitized_label.is_empty() {
        "pre-edit".to_string()
    } else {
        sanitized_label
    };

    // Use an isolated temporary index file (non-existent path inside a tempdir so git initializes it cleanly).
    let temp_dir = tempfile::tempdir().map_err(|e| RunnerError::Git(e.to_string()))?;
    let temp_index = temp_dir.path().join("sisu.index");

    let add_out = Command::new("git")
        .args(["add", "-A"])
        .env("GIT_INDEX_FILE", &temp_index)
        .current_dir(workspace)
        .output()
        .map_err(|e| RunnerError::Git(format!("failed to execute git add: {e}")))?;
    if !add_out.status.success() {
        return Err(RunnerError::Git(format!(
            "git add -A failed: {}",
            String::from_utf8_lossy(&add_out.stderr).trim()
        )));
    }

    let tree_out = Command::new("git")
        .args(["write-tree"])
        .env("GIT_INDEX_FILE", &temp_index)
        .current_dir(workspace)
        .output()
        .map_err(|e| RunnerError::Git(format!("failed to execute git write-tree: {e}")))?;
    if !tree_out.status.success() {
        return Err(RunnerError::Git(format!(
            "git write-tree failed: {}",
            String::from_utf8_lossy(&tree_out.stderr).trim()
        )));
    }
    let tree_sha = String::from_utf8_lossy(&tree_out.stdout).trim().to_string();

    let head_sha = Command::new("git")
        .args(["rev-parse", "--verify", "HEAD"])
        .current_dir(workspace)
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string());

    let mut commit_cmd = Command::new("git");
    commit_cmd
        .args([
            "-c",
            "user.name=Sisu",
            "-c",
            "user.email=sisu@local",
            "commit-tree",
            &tree_sha,
            "-m",
            &format!("sisu checkpoint: {sanitized_label}"),
        ])
        .current_dir(workspace);
    if let Some(parent) = &head_sha {
        commit_cmd.args(["-p", parent]);
    }
    let commit_out = commit_cmd
        .output()
        .map_err(|e| RunnerError::Git(format!("failed to execute git commit-tree: {e}")))?;
    if !commit_out.status.success() {
        return Err(RunnerError::Git(format!(
            "git commit-tree failed: {}",
            String::from_utf8_lossy(&commit_out.stderr).trim()
        )));
    }
    let commit_sha = String::from_utf8_lossy(&commit_out.stdout)
        .trim()
        .to_string();

    let ref_name = format!("refs/sisu/checkpoints/{}-{sanitized_label}", now_ms());
    let ref_out = Command::new("git")
        .args(["update-ref", &ref_name, &commit_sha])
        .current_dir(workspace)
        .output()
        .map_err(|e| RunnerError::Git(format!("failed to execute git update-ref: {e}")))?;
    if !ref_out.status.success() {
        return Err(RunnerError::Git(format!(
            "git update-ref failed: {}",
            String::from_utf8_lossy(&ref_out.stderr).trim()
        )));
    }

    Ok(CheckpointOutcome::Created(GitCheckpoint {
        ref_name,
        commit_sha,
        label: sanitized_label,
    }))
}

/// Restores workspace files to the exact state captured in `checkpoint`.
pub fn restore_checkpoint(workspace: &Path, checkpoint: &GitCheckpoint) -> Result<(), RunnerError> {
    let out = Command::new("git")
        .args(["checkout", &checkpoint.commit_sha, "--", "."])
        .current_dir(workspace)
        .output()
        .map_err(|e| RunnerError::Git(format!("failed to restore checkpoint: {e}")))?;
    if !out.status.success() {
        return Err(RunnerError::Git(format!(
            "git checkout failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn creates_non_destructive_checkpoint_and_restores_files() {
        let tmp = tempfile::tempdir().unwrap();
        let init = Command::new("git")
            .args(["init"])
            .current_dir(tmp.path())
            .output()
            .unwrap();
        assert!(init.status.success());

        let file = tmp.path().join("src.rs");
        fs::write(&file, "fn broken() { original(); }\n").unwrap();

        let outcome = create_checkpoint(tmp.path(), "before-repair").unwrap();
        let CheckpointOutcome::Created(cp) = outcome else {
            panic!("expected git checkpoint");
        };
        assert!(cp.ref_name.starts_with("refs/sisu/checkpoints/"));
        assert_eq!(cp.commit_sha.len(), 40);

        // Mutate file on disk, then restore from checkpoint.
        fs::write(&file, "fn broken() { mutated(); }\n").unwrap();
        restore_checkpoint(tmp.path(), &cp).unwrap();
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "fn broken() { original(); }\n"
        );
    }
}
