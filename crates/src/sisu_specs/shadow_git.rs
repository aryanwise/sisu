use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{bail, Context, Result};

use crate::sisu_specs::workspace_state::SISU_DIR_NAME;

pub const SHADOW_GIT_DIR_NAME: &str = "shadow.git";
const BASELINE_COMMIT_MSG: &str = "sisu: baseline";
const SHADOW_EXCLUDES: [&str; 4] = [".sisu/", ".venv/", "target/", "node_modules/"];

/// Summary of changed and newly added non-excluded workspace files relative to
/// a previous `shadow.git` checkpoint commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShadowDiff {
    pub base_ref: String,
    pub changed_files: Vec<String>,
    pub has_changes: bool,
}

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

    /// Returns `true` if the project working tree has no tracked or untracked
    /// changes relative to the current `shadow.git` `HEAD` (ignoring excluded
    /// paths like `.sisu/`, `.venv/`, `target/`, and `node_modules/`).
    pub fn is_clean(&self) -> Result<bool> {
        let out = self.run_git_worktree(
            &["status", "--porcelain"],
            "check shadow.git working tree cleanliness",
        )?;
        Ok(out.stdout.is_empty())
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

    /// Stage all non-excluded workspace changes and create a checkpoint snapshot
    /// commit inside `.sisu/shadow.git`. Never touches `<project_root>/.git`.
    ///
    /// Returns the short commit hash of the created snapshot.
    pub fn snapshot(&self, message: &str) -> Result<String> {
        let msg = message.trim();
        if msg.is_empty() {
            bail!("shadow.git snapshot message cannot be empty");
        }
        if !self.exists() {
            bail!(
                "shadow.git is not initialized at {} (call init_baseline first)",
                self.git_dir.display()
            );
        }

        self.run_git_worktree(&["add", "-A"], "stage workspace changes for snapshot")?;
        self.run_git_worktree(
            &["commit", "--allow-empty", "-m", msg],
            "create checkpoint snapshot commit in shadow.git",
        )?;

        let out = self.run_git_dir_only(
            &["rev-parse", "--short", "HEAD"],
            "read shadow.git snapshot commit hash",
        )?;
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    /// Roll the project working tree back to a previous `shadow.git` commit/ref
    /// (`git reset --hard <target_ref>` + `git clean -fd`).
    ///
    /// Uses `git clean -fd` (without `-x`) so excluded internal/env paths
    /// (`.sisu/`, `.venv/`, `target/`, `node_modules/`) and any user `.git/`
    /// repository are strictly preserved.
    ///
    /// Returns the short commit hash that `HEAD` now points to.
    pub fn rollback(&self, target_ref: &str) -> Result<String> {
        let target = target_ref.trim();
        if target.is_empty() {
            bail!("shadow.git rollback target commit/ref cannot be empty");
        }
        if !self.exists() {
            bail!(
                "shadow.git is not initialized at {}",
                self.git_dir.display()
            );
        }

        // Validate commit ref exists BEFORE touching the working tree.
        let verify_arg = format!("{target}^{{commit}}");
        self.run_git_dir_only(
            &["rev-parse", "--verify", "--quiet", &verify_arg],
            &format!("verify shadow.git rollback target '{target}'"),
        )?;

        self.run_git_worktree(
            &["reset", "--hard", target],
            &format!("reset workspace to shadow.git ref '{target}'"),
        )?;
        self.run_git_worktree(
            &["clean", "-fd"],
            "clean untracked non-excluded files during shadow.git rollback",
        )?;

        let out = self.run_git_dir_only(
            &["rev-parse", "--short", "HEAD"],
            "read shadow.git HEAD after rollback",
        )?;
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    /// Inspect tracked modifications/deletions AND newly created untracked
    /// non-excluded files in `<project_root>` compared against `base_ref`.
    pub fn diff_summary_from(&self, base_ref: &str) -> Result<ShadowDiff> {
        let base = base_ref.trim();
        if base.is_empty() {
            bail!("shadow.git diff base_ref cannot be empty");
        }
        if !self.exists() {
            bail!("shadow.git is not initialized at {}", self.git_dir.display());
        }

        let mut files = std::collections::BTreeSet::new();

        // 1. Modified / added / deleted tracked files relative to `base_ref`.
        let tracked_out = self.run_git_worktree(
            &["diff", "--name-only", base],
            &format!("diff tracked files against shadow.git ref '{base}'"),
        )?;
        for line in String::from_utf8_lossy(&tracked_out.stdout).lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                files.insert(trimmed.to_owned());
            }
        }

        // 2. Newly created untracked files (strictly respecting info/exclude & .gitignore).
        let untracked_out = self.run_git_worktree(
            &["ls-files", "--others", "--exclude-standard"],
            "list untracked non-excluded files in shadow.git worktree",
        )?;
        for line in String::from_utf8_lossy(&untracked_out.stdout).lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                files.insert(trimmed.to_owned());
            }
        }

        let changed_files: Vec<String> = files.into_iter().collect();
        let has_changes = !changed_files.is_empty();
        Ok(ShadowDiff {
            base_ref: base.to_owned(),
            changed_files,
            has_changes,
        })
    }

    /// Return a size-bounded unified diff patch against `base_ref` (including
    /// previews of newly added untracked files) for inspection by `judge/`.
    pub fn diff_patch_from(&self, base_ref: &str, max_bytes: usize) -> Result<String> {
        let summary = self.diff_summary_from(base_ref)?;
        if !summary.has_changes {
            return Ok(String::new());
        }

        let mut patch = String::new();
        let tracked_diff = self.run_git_worktree(
            &[
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                base_ref,
            ],
            &format!("generate unified diff against shadow.git ref '{base_ref}'"),
        )?;
        patch.push_str(&String::from_utf8_lossy(&tracked_diff.stdout));

        // Append newly added untracked files (which `git diff <base>` omits).
        let untracked_out = self.run_git_worktree(
            &["ls-files", "--others", "--exclude-standard"],
            "list untracked files for diff patch",
        )?;
        for rel in String::from_utf8_lossy(&untracked_out.stdout).lines() {
            let rel = rel.trim();
            if rel.is_empty() || patch.len() >= max_bytes {
                continue;
            }
            let path = self.project_dir.join(rel);
            if !std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_file()) {
                continue;
            }
            if let Ok(content) = std::fs::read_to_string(path) {
                patch.push_str(&format!("\n--- /dev/null\n+++ b/{rel}\n"));
                for line in content.lines() {
                    patch.push('+');
                    patch.push_str(line);
                    patch.push('\n');
                    if patch.len() >= max_bytes {
                        break;
                    }
                }
            }
        }

        if patch.len() > max_bytes {
            let mut end = max_bytes;
            while end > 0 && !patch.is_char_boundary(end) {
                end -= 1;
            }
            patch.truncate(end);
            patch.push_str("\n... [diff truncated]\n");
        }
        Ok(patch)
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

    #[cfg(unix)]
    #[test]
    fn worktree_patch_does_not_read_an_untracked_symlink_target() {
        let base = std::env::temp_dir().join(format!(
            "sisu-shadow-symlink-preview-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("project");
        std::fs::create_dir_all(&root).unwrap();
        let shadow = ShadowGit::new(&root);
        let baseline = shadow.init_baseline().unwrap();
        let outside = base.join("outside.txt");
        std::fs::write(&outside, "outside file contents").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("linked.txt")).unwrap();
        std::fs::write(root.join("inside.txt"), "inside file contents").unwrap();

        assert!(
            shadow.diff_summary_from(&baseline).unwrap().changed_files.contains(&"linked.txt".to_owned())
        );
        let patch = shadow.diff_patch_from(&baseline, 4096).unwrap();
        assert!(patch.contains("inside file contents"));
        assert!(!patch.contains("outside file contents"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn initializes_isolated_shadow_git_and_excludes_internal_dirs() {
        let root =
            std::env::temp_dir().join(format!("sisu-shadow-git-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".sisu/shards/python_pydantic_2_14")).unwrap();
        std::fs::create_dir_all(root.join(".venv")).unwrap();
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::create_dir_all(root.join("node_modules")).unwrap();

        std::fs::write(root.join(".gitignore"), ".venv/\n.sisu/\n").unwrap();
        std::fs::write(root.join("main.py"), "print('hi')\n").unwrap();
        std::fs::write(root.join(".sisu/spec.toml"), "goal = 'test'\n").unwrap();
        std::fs::write(
            root.join(".sisu/shards/python_pydantic_2_14/meta.json"),
            "{}",
        )
        .unwrap();
        std::fs::write(root.join(".venv/ignore.txt"), "x").unwrap();
        std::fs::write(root.join("target/ignore.bin"), "x").unwrap();
        std::fs::write(root.join("node_modules/ignore.js"), "x").unwrap();

        let shadow = ShadowGit::new(&root);
        let sha = shadow.init_baseline().unwrap();
        assert!(!sha.is_empty());
        assert!(shadow.is_clean().unwrap());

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

        // Modifying a workspace source file makes the shadow tree dirty.
        std::fs::write(root.join("main.py"), "print('changed')\n").unwrap();
        assert!(!shadow.is_clean().unwrap());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn snapshot_and_rollback_restore_workspace_and_preserve_excluded_dirs() {
        let root = std::env::temp_dir().join(format!(
            "sisu-shadow-rollback-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".sisu/shards/python_pydantic_2_14")).unwrap();
        std::fs::create_dir_all(root.join(".venv")).unwrap();
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::create_dir_all(root.join("node_modules")).unwrap();

        std::fs::write(root.join(".gitignore"), ".venv/\n.sisu/\n").unwrap();
        std::fs::write(root.join("main.py"), "v1 = True\n").unwrap();
        std::fs::write(root.join("helper.py"), "def helper(): return 1\n").unwrap();
        std::fs::write(root.join(".sisu/spec.toml"), "goal = 'test'\n").unwrap();
        std::fs::write(
            root.join(".sisu/shards/python_pydantic_2_14/meta.json"),
            "{}",
        )
        .unwrap();
        std::fs::write(root.join(".venv/keep.txt"), "venv").unwrap();
        std::fs::write(root.join("target/keep.bin"), "target").unwrap();
        std::fs::write(root.join("node_modules/keep.js"), "nm").unwrap();

        let shadow = ShadowGit::new(&root);
        let baseline = shadow.init_baseline().unwrap();

        // Advance workspace and take milestone checkpoint snapshot.
        std::fs::write(root.join("main.py"), "v2 = True\n").unwrap();
        let checkpoint = shadow.snapshot("sisu: milestone m1").unwrap();
        assert_ne!(checkpoint, baseline);
        assert!(shadow.is_clean().unwrap());

        // Simulate a failed attempt: modify tracked file, delete tracked file, add untracked dir/file.
        std::fs::write(root.join("main.py"), "broken syntax ???\n").unwrap();
        std::fs::remove_file(root.join("helper.py")).unwrap();
        std::fs::create_dir_all(root.join("bad_gen")).unwrap();
        std::fs::write(root.join("bad_gen/junk.py"), "junk").unwrap();
        assert!(!shadow.is_clean().unwrap());

        // Invalid ref must fail without touching workspace.
        assert!(shadow.rollback("nonexistent-deadbeef-ref").is_err());
        assert_eq!(
            std::fs::read_to_string(root.join("main.py")).unwrap(),
            "broken syntax ???\n"
        );

        // Rollback to milestone checkpoint.
        let rolled_head = shadow.rollback(&checkpoint).unwrap();
        assert_eq!(rolled_head, checkpoint);
        assert!(shadow.is_clean().unwrap());
        assert_eq!(
            std::fs::read_to_string(root.join("main.py")).unwrap(),
            "v2 = True\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("helper.py")).unwrap(),
            "def helper(): return 1\n"
        );
        assert!(!root.join("bad_gen").exists());

        // Excluded internal/env directories must remain completely intact.
        assert!(root.join(".sisu/spec.toml").is_file());
        assert!(root.join(".sisu/shards/python_pydantic_2_14/meta.json").is_file());
        assert!(root.join(".venv/keep.txt").is_file());
        assert!(root.join("target/keep.bin").is_file());
        assert!(root.join("node_modules/keep.js").is_file());

        // Can also roll all the way back to initial baseline.
        let back_to_base = shadow.rollback(&baseline).unwrap();
        assert_eq!(back_to_base, baseline);
        assert_eq!(
            std::fs::read_to_string(root.join("main.py")).unwrap(),
            "v1 = True\n"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
