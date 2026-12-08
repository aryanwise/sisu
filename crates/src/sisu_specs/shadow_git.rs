use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{bail, Context, Result};

use crate::sisu_specs::workspace_state::SISU_DIR_NAME;

pub const SHADOW_GIT_DIR_NAME: &str = "shadow.git";
const BASELINE_COMMIT_MSG: &str = "sisu: baseline";
const SHADOW_EXCLUDES: [&str; 4] = [".sisu/", ".venv/", "target/", "node_modules/"];

/// Isolated bare Git repository at `<project_root>/.sisu/shadow.git` used for
/// local snapshots without touching `<project_root>/.git` or remote repos.
#[derive(Debug, Clone)]
pub struct ShadowGit {
    project_dir: PathBuf,
    git_dir: PathBuf,
}

impl ShadowGit {
    pub fn new(project_dir: impl Into<PathBuf>) -> Self {
        let project_dir = project_dir.into();
        let git_dir = project_dir.join(SISU_DIR_NAME).join(SHADOW_GIT_DIR_NAME);
        Self {
            project_dir,
            git_dir,
        }
    }

    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    /// Returns `true` if the bare shadow repo already exists on disk.
    pub fn exists(&self) -> bool {
        self.git_dir.join("HEAD").is_file()
    }

    /// Return the current short HEAD commit hash of `shadow.git`, if any commit exists.
    pub fn head_commit(&self) -> Result<Option<String>> {
        if !self.exists() {
            return Ok(None);
        }
        let mut cmd = Command::new("git");
        cmd.current_dir(&self.project_dir)
            .env("GIT_DIR", &self.git_dir)
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
            .args(["rev-parse", "--short", "HEAD"]);
        let output = cmd
            .output()
            .context("failed to execute git to inspect shadow.git HEAD")?;
        if !output.status.success() {
            return Ok(None);
        }
        let sha = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if sha.is_empty() {
            Ok(None)
        } else {
            Ok(Some(sha))
        }
    }

    /// Reuse an existing `shadow.git` history if already initialized, or
    /// bootstrap a fresh baseline snapshot otherwise.
    ///
    /// Returns `(short_head_sha, was_newly_initialized)`.
    pub fn ensure_initialized(&self) -> Result<(String, bool)> {
        if let Some(existing_head) = self.head_commit()? {
            return Ok((existing_head, false));
        }
        let baseline = self.init_baseline()?;
        Ok((baseline, true))
    }

    /// Initialize `<project_root>/.sisu/shadow.git`, configure local Sisu
    /// identity + excludes, and create the `"sisu: baseline"` snapshot commit.
    ///
    /// Returns the short commit hash of the baseline commit.
    pub fn init_baseline(&self) -> Result<String> {
        if let Some(parent) = self.git_dir.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }

        // 1. Initialize isolated bare repository (without GIT_WORK_TREE set).
        let mut init_cmd = Command::new("git");
        init_cmd
            .current_dir(&self.project_dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
            .args(["init", "--bare"])
            .arg(&self.git_dir);
        run_git(init_cmd, "initialize bare shadow.git repository")?;

        // 2. Configure local identity and disable commit signing inside shadow.git only.
        self.run_git_dir_only(&["config", "user.name", "Sisu"], "set shadow.git user.name")?;
        self.run_git_dir_only(
            &["config", "user.email", "sisu@local"],
            "set shadow.git user.email",
        )?;
        self.run_git_dir_only(
            &["config", "commit.gpgsign", "false"],
            "disable gpg signing in shadow.git",
        )?;

        // 3. Populate shadow.git/info/exclude so large/internal dirs never bloat snapshots.
        let info_dir = self.git_dir.join("info");
        std::fs::create_dir_all(&info_dir)
            .with_context(|| format!("failed to create {}", info_dir.display()))?;
        let exclude_path = info_dir.join("exclude");
        let exclude_content = format!("{}\n", SHADOW_EXCLUDES.join("\n"));
        std::fs::write(&exclude_path, exclude_content)
            .with_context(|| format!("failed to write {}", exclude_path.display()))?;

        // 4. Stage workspace files and record the baseline snapshot commit.
        self.run_git_worktree(&["add", "-A"], "stage workspace files in shadow.git")?;
        self.run_git_worktree(
            &["commit", "--allow-empty", "-m", BASELINE_COMMIT_MSG],
            "create baseline commit in shadow.git",
        )?;

        let out = self.run_git_dir_only(
            &["rev-parse", "--short", "HEAD"],
            "read shadow.git baseline commit hash",
        )?;
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    fn run_git_dir_only(&self, args: &[&str], context: &str) -> Result<Output> {
        let mut cmd = Command::new("git");
        cmd.current_dir(&self.project_dir)
            .env("GIT_DIR", &self.git_dir)
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
            .args(args);
        run_git(cmd, context)
    }

    fn run_git_worktree(&self, args: &[&str], context: &str) -> Result<Output> {
        let mut cmd = Command::new("git");
        cmd.current_dir(&self.project_dir)
            .env("GIT_DIR", &self.git_dir)
            .env("GIT_WORK_TREE", &self.project_dir)
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
            .args(args);
        run_git(cmd, context)
    }
}

fn run_git(mut cmd: Command, context: &str) -> Result<Output> {
    let output = cmd
        .output()
        .with_context(|| format!("failed to execute git to {context}"))?;
    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "git failed while attempting to {context} (exit {}):\nstdout: {}\nstderr: {}",
            output.status,
            stdout.trim(),
            stderr.trim()
        );
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initializes_isolated_shadow_git_and_excludes_internal_dirs() {
        let root =
            std::env::temp_dir().join(format!("sisu-shadow-git-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".sisu")).unwrap();
        std::fs::create_dir_all(root.join(".venv")).unwrap();
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::create_dir_all(root.join("node_modules")).unwrap();

        std::fs::write(root.join(".gitignore"), ".venv/\n.sisu/\n").unwrap();
        std::fs::write(root.join("main.py"), "print('hi')\n").unwrap();
        std::fs::write(root.join(".sisu/spec.toml"), "goal = 'test'\n").unwrap();
        std::fs::write(root.join(".venv/ignore.txt"), "x").unwrap();
        std::fs::write(root.join("target/ignore.bin"), "x").unwrap();
        std::fs::write(root.join("node_modules/ignore.js"), "x").unwrap();

        let shadow = ShadowGit::new(&root);
        let sha = shadow.init_baseline().unwrap();
        assert!(!sha.is_empty());

        // Project root must NOT get a `.git` folder.
        assert!(!root.join(".git").exists());

        // Verify commit subject and author.
        let log_out = Command::new("git")
            .env("GIT_DIR", shadow.git_dir())
            .args(["log", "-1", "--format=%an <%ae> | %s"])
            .output()
            .unwrap();
        assert!(log_out.status.success());
        let log_line = String::from_utf8_lossy(&log_out.stdout).trim().to_owned();
        assert_eq!(log_line, "Sisu <sisu@local> | sisu: baseline");

        // Verify excluded paths are absent from the snapshot tree.
        let tree_out = Command::new("git")
            .env("GIT_DIR", shadow.git_dir())
            .args(["ls-tree", "-r", "--name-only", "HEAD"])
            .output()
            .unwrap();
        assert!(tree_out.status.success());
        let files: Vec<String> = String::from_utf8_lossy(&tree_out.stdout)
            .lines()
            .map(str::to_owned)
            .collect();
        assert!(files.contains(&".gitignore".to_owned()));
        assert!(files.contains(&"main.py".to_owned()));
        assert!(!files.iter().any(|f| f.starts_with(".sisu/")));
        assert!(!files.iter().any(|f| f.starts_with(".venv/")));
        assert!(!files.iter().any(|f| f.starts_with("target/")));
        assert!(!files.iter().any(|f| f.starts_with("node_modules/")));

        let _ = std::fs::remove_dir_all(&root);
    }
}
