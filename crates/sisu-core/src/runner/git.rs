use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use super::RunnerError;
use crate::state::now_ms;

const CHECKPOINTS: &str = "refs/sisu/checkpoints/";
const STATE_DIR: &str = ":(top,glob,icase)**/.sisu";
const STATE_CONTENTS: &str = ":(top,glob,icase)**/.sisu/**";
const EXCLUDE_STATE_DIR: &str = ":(top,exclude,glob,icase)**/.sisu";
const EXCLUDE_STATE_CONTENTS: &str = ":(top,exclude,glob,icase)**/.sisu/**";
static CHECKPOINT_SEQUENCE: AtomicU64 = AtomicU64::new(0);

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

/// One changed path and the content digest observed in the workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointFile {
    pub path: PathBuf,
    /// SHA-256 of raw workspace bytes, or `None` if the path does not exist.
    pub workspace_digest: Option<String>,
}

/// Changes in the selected workspace since a checkpoint.
#[derive(Debug, Clone, Serialize)]
pub struct CheckpointDiff {
    pub checkpoint: GitCheckpoint,
    pub patch: String,
    pub files: Vec<CheckpointFile>,
}

/// Paths updated and removed by a selective restore.
#[derive(Debug, Clone, Serialize)]
pub struct RestoreReport {
    pub checkpoint: GitCheckpoint,
    pub restored: Vec<PathBuf>,
    pub removed: Vec<PathBuf>,
}

pub fn checkpoint_digest(content: &[u8]) -> String {
    hex::encode(Sha256::digest(content))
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

    let snapshot = WorktreeSnapshot::capture(workspace)?;
    let tree_sha = snapshot.tree(workspace)?;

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

    let sequence = CHECKPOINT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let ref_name = format!(
        "{CHECKPOINTS}{}-{}-{sequence:016x}-{sanitized_label}",
        now_ms(),
        std::process::id()
    );
    let ref_out = Command::new("git")
        .args(["update-ref", &ref_name, &commit_sha, ""])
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

/// Lists checkpoints in the workspace's repository, most recent first.
pub fn list_checkpoints(workspace: &Path) -> Result<Vec<GitCheckpoint>, RunnerError> {
    let output = git_output(
        git_at(workspace).args([
            "for-each-ref",
            "--sort=-refname",
            "--format=%(refname)%09%(objectname)%09%(subject)",
            CHECKPOINTS,
        ]),
        "list Sisu checkpoints",
    )?;
    let mut checkpoints = Vec::new();
    for line in git_text(&output.stdout)?.lines() {
        let Some((ref_name, remainder)) = line.split_once('\t') else {
            return Err(RunnerError::Git("Invalid checkpoint reference.".into()));
        };
        let Some((commit_sha, subject)) = remainder.split_once('\t') else {
            return Err(RunnerError::Git("Invalid checkpoint metadata.".into()));
        };
        checkpoints.push(GitCheckpoint {
            ref_name: ref_name.to_string(),
            commit_sha: commit_sha.to_string(),
            label: subject
                .strip_prefix("sisu checkpoint: ")
                .unwrap_or(subject)
                .to_string(),
        });
    }
    Ok(checkpoints)
}

/// Shows workspace changes since a checkpoint, including new non-ignored files.
pub fn checkpoint_diff(workspace: &Path, id: Option<&str>) -> Result<CheckpointDiff, RunnerError> {
    checkpoint_diff_paths(workspace, id, &[])
}

/// Shows only the selected workspace paths. An empty selection shows all changes.
pub fn checkpoint_diff_paths(
    workspace: &Path,
    id: Option<&str>,
    paths: &[PathBuf],
) -> Result<CheckpointDiff, RunnerError> {
    for path in paths {
        validate_restore_path(path)?;
    }
    let checkpoint = find_checkpoint(workspace, id)?;
    let snapshot = WorktreeSnapshot::capture(workspace)?;
    let patch = git_output(
        &mut snapshot.diff_command(workspace, &checkpoint, paths, false),
        "diff against Sisu checkpoint",
    )?;
    let files = snapshot
        .changed_paths(workspace, &checkpoint, paths)?
        .into_iter()
        .map(|path| {
            if !paths.is_empty() && !paths.contains(&path) {
                return Err(RunnerError::Git(
                    "Select individual files for a checkpoint preview.".into(),
                ));
            }
            let workspace_digest = workspace_digest(workspace, &path)?;
            Ok(CheckpointFile {
                path,
                workspace_digest,
            })
        })
        .collect::<Result<_, RunnerError>>()?;
    Ok(CheckpointDiff {
        checkpoint,
        patch: String::from_utf8_lossy(&patch.stdout).into_owned(),
        files,
    })
}

/// Computes the SHA-256 of a file's raw recorded bytes, or returns `None` if absent.
pub fn checkpoint_file_digest(
    workspace: &Path,
    id: &str,
    path: &Path,
) -> Result<Option<String>, RunnerError> {
    validate_restore_path(path)?;
    let checkpoint = find_checkpoint(workspace, Some(id))?;
    let Some(blob) = checkpoint_blob(workspace, &checkpoint, path)? else {
        return Ok(None);
    };
    let output = git_output(
        git_at(workspace).args(["cat-file", "blob", &blob]),
        "read the checkpoint file",
    )?;
    Ok(Some(checkpoint_digest(&output.stdout)))
}

/// Restores precisely the selected files while preserving the branch and user's index.
///
/// Every selected path is checked against its expected workspace digest before any
/// writes. A new file is removed only if it matches the expected content and was
/// absent in the checkpoint.
pub fn restore_checkpoint_changes(
    workspace: &Path,
    id: &str,
    files: &[CheckpointFile],
) -> Result<RestoreReport, RunnerError> {
    if files.is_empty() {
        return Err(RunnerError::Git(
            "No paths were selected for restore.".into(),
        ));
    }
    let selected_paths: Vec<_> = files.iter().map(|file| file.path.clone()).collect();
    for path in &selected_paths {
        validate_restore_path(path)?;
    }
    let checkpoint = find_checkpoint(workspace, Some(id))?;
    let snapshot = WorktreeSnapshot::capture(workspace)?;
    let changed = snapshot
        .changed_paths(workspace, &checkpoint, &selected_paths)?
        .into_iter()
        .collect::<HashSet<_>>();
    let mut paths = Vec::new();
    let mut restored = Vec::new();
    let mut removed = Vec::new();
    let mut seen = HashSet::new();
    for file in files {
        let current = workspace_digest(workspace, &file.path)?;
        if current != file.workspace_digest {
            return Err(RunnerError::Git(format!(
                "Restore stopped because '{}' changed since it was recorded.",
                file.path.display()
            )));
        }
        if !seen.insert(&file.path) || !changed.contains(&file.path) {
            continue;
        }
        if checkpoint_blob(workspace, &checkpoint, &file.path)?.is_some() {
            restored.push(file.path.clone());
        } else {
            removed.push(file.path.clone());
        }
        paths.push(&file.path);
    }
    if !paths.is_empty() {
        git_output(
            snapshot
                .command(workspace)
                .env("GIT_LITERAL_PATHSPECS", "1")
                .args([
                    "restore",
                    "--worktree",
                    "--source",
                    &checkpoint.commit_sha,
                    "--",
                ])
                .args(paths),
            "restore selected checkpoint files",
        )?;
    }
    Ok(RestoreReport {
        checkpoint,
        restored,
        removed,
    })
}

fn checkpoint_blob(
    workspace: &Path,
    checkpoint: &GitCheckpoint,
    path: &Path,
) -> Result<Option<String>, RunnerError> {
    let item = git_output(
        git_at(workspace)
            .env("GIT_LITERAL_PATHSPECS", "1")
            .args(["ls-tree", "-z", &checkpoint.commit_sha, "--"])
            .arg(path),
        "inspect checkpoint file",
    )?;
    if item.stdout.is_empty() {
        return Ok(None);
    }
    let metadata = item
        .stdout
        .split(|byte| *byte == b'\t')
        .next()
        .unwrap_or_default();
    let metadata = git_text(metadata)?;
    if let Some(blob) = metadata
        .strip_prefix("100644 blob ")
        .or_else(|| metadata.strip_prefix("100755 blob "))
    {
        return Ok(Some(blob.into()));
    }
    Err(RunnerError::Git(format!(
        "Checkpoint path '{}' is not a regular file.",
        path.display()
    )))
}

fn find_checkpoint(workspace: &Path, id: Option<&str>) -> Result<GitCheckpoint, RunnerError> {
    let checkpoints = list_checkpoints(workspace)?;
    if let Some(id) = id {
        checkpoints
            .into_iter()
            .find(|checkpoint| {
                checkpoint.ref_name == id
                    || checkpoint.ref_name.strip_prefix(CHECKPOINTS) == Some(id)
                    || checkpoint.commit_sha == id
            })
            .ok_or_else(|| RunnerError::Git(format!("Unknown Sisu checkpoint '{id}'.")))
    } else {
        checkpoints.into_iter().next().ok_or_else(|| {
            RunnerError::Git("No Sisu checkpoints. Run `sisu checkpoint` first.".into())
        })
    }
}

struct WorktreeSnapshot {
    _directory: TempDir,
    index: PathBuf,
}

impl WorktreeSnapshot {
    fn capture(workspace: &Path) -> Result<Self, RunnerError> {
        let root = git_output(
            git_at(workspace).args(["rev-parse", "--show-toplevel"]),
            "find the workspace Git root",
        )?;
        let root = Path::new(git_text(&root.stdout)?.trim_end_matches(['\r', '\n']));
        let directory = tempfile::tempdir().map_err(|error| RunnerError::Git(error.to_string()))?;
        let snapshot = Self {
            index: directory.path().join("index"),
            _directory: directory,
        };
        // Seed the isolated index with HEAD so tracked files that also match an
        // ignore rule stay in the snapshot. A new repository has no HEAD tree.
        if git_at(root)
            .args(["rev-parse", "--verify", "HEAD"])
            .output()
            .map_err(|error| RunnerError::Git(error.to_string()))?
            .status
            .success()
        {
            git_output(
                snapshot.command(root).args(["read-tree", "HEAD"]),
                "seed the checkpoint index",
            )?;
            git_output(
                snapshot.command(root).args([
                    "rm",
                    "-r",
                    "-f",
                    "--cached",
                    "--ignore-unmatch",
                    "--",
                    STATE_DIR,
                    STATE_CONTENTS,
                ]),
                "exclude Sisu state from the checkpoint",
            )?;
        }
        git_output(
            snapshot.command(root).args([
                "add",
                "-A",
                "--",
                ".",
                EXCLUDE_STATE_DIR,
                EXCLUDE_STATE_CONTENTS,
            ]),
            "snapshot the Git worktree",
        )?;
        Ok(snapshot)
    }

    fn command(&self, workspace: &Path) -> Command {
        let mut command = git_at(workspace);
        command.env("GIT_INDEX_FILE", &self.index);
        command
    }

    fn tree(&self, workspace: &Path) -> Result<String, RunnerError> {
        let output = git_output(
            self.command(workspace).arg("write-tree"),
            "write the checkpoint tree",
        )?;
        Ok(git_text(&output.stdout)?.trim_end().to_string())
    }

    fn diff_command(
        &self,
        workspace: &Path,
        checkpoint: &GitCheckpoint,
        paths: &[PathBuf],
        names_only: bool,
    ) -> Command {
        let mut command = self.command(workspace);
        command.args([
            "diff",
            "--cached",
            "--relative",
            "--no-renames",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
        ]);
        if names_only {
            command.args(["--name-only", "-z"]);
        }
        command.args([&checkpoint.commit_sha, "--"]);
        if paths.is_empty() {
            command.arg(".");
        } else {
            command.args(paths.iter().map(|path| {
                let mut literal = OsString::from(":(literal)");
                literal.push(path);
                literal
            }));
        }
        command.args([EXCLUDE_STATE_DIR, EXCLUDE_STATE_CONTENTS]);
        command
    }

    fn changed_paths(
        &self,
        workspace: &Path,
        checkpoint: &GitCheckpoint,
        paths: &[PathBuf],
    ) -> Result<Vec<PathBuf>, RunnerError> {
        let output = git_output(
            &mut self.diff_command(workspace, checkpoint, paths, true),
            "list paths changed since the checkpoint",
        )?;
        Ok(git_text(&output.stdout)?
            .split_terminator('\0')
            .map(PathBuf::from)
            .collect())
    }
}

fn validate_restore_path(path: &Path) -> Result<(), RunnerError> {
    if path.as_os_str().is_empty()
        || path.components().any(|component| match component {
            Component::Normal(name) => {
                let name = name.to_string_lossy();
                name.eq_ignore_ascii_case(".git") || name.eq_ignore_ascii_case(".sisu")
            }
            _ => true,
        })
    {
        return Err(RunnerError::Git(format!(
            "'{}' is not a restorable workspace path.",
            path.display()
        )));
    }
    Ok(())
}

fn workspace_digest(workspace: &Path, path: &Path) -> Result<Option<String>, RunnerError> {
    validate_restore_path(path)?;
    let mut full = workspace.to_path_buf();
    let mut components = path.components().peekable();
    while let Some(component) = components.next() {
        full.push(component);
        let metadata = match fs::symlink_metadata(&full) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(RunnerError::Git(format!("{}: {error}", full.display()))),
        };
        let valid_type = if components.peek().is_some() {
            metadata.is_dir()
        } else {
            metadata.is_file()
        };
        if !valid_type {
            return Err(RunnerError::Git(format!(
                "'{}' is not a regular workspace file or has a non-directory parent.",
                path.display()
            )));
        }
    }
    let mut file = File::open(&full)
        .map_err(|error| RunnerError::Git(format!("{}: {error}", full.display())))?;
    let mut digest = Sha256::new();
    let mut buffer = [0; 8192];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| RunnerError::Git(format!("{}: {error}", full.display())))?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
    }
    Ok(Some(hex::encode(digest.finalize())))
}

fn git_text(bytes: &[u8]) -> Result<&str, RunnerError> {
    std::str::from_utf8(bytes)
        .map_err(|_| RunnerError::Git("Git returned an unsupported non-UTF-8 path.".into()))
}

fn git_at(workspace: &Path) -> Command {
    let mut command = Command::new("git");
    command.current_dir(workspace);
    command
}

fn git_output(command: &mut Command, action: &str) -> Result<Output, RunnerError> {
    let output = command
        .output()
        .map_err(|error| RunnerError::Git(format!("Cannot {action}: {error}")))?;
    if output.status.success() {
        Ok(output)
    } else {
        Err(RunnerError::Git(format!(
            "Cannot {action}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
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

    fn repository() -> TempDir {
        let tmp = tempfile::tempdir().unwrap();
        git_output(git_at(tmp.path()).args(["init", "-q"]), "initialize Git").unwrap();
        tmp
    }

    fn checkpoint(workspace: &Path) -> GitCheckpoint {
        let CheckpointOutcome::Created(checkpoint) =
            create_checkpoint(workspace, "before-build").unwrap()
        else {
            panic!("expected a Git checkpoint")
        };
        checkpoint
    }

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

    #[test]
    fn selective_restore_removes_generated_files_and_preserves_the_index() {
        let repo = repository();
        let workspace = repo.path();
        fs::write(workspace.join("existing.rs"), "fn before() {}\n").unwrap();
        fs::write(workspace.join("unrelated"), "user version\n").unwrap();
        git_output(
            git_at(workspace).args(["add", "--", "unrelated"]),
            "stage an unrelated edit",
        )
        .unwrap();
        let index_before = fs::read(workspace.join(".git/index")).unwrap();
        let saved = checkpoint(workspace);
        fs::write(workspace.join("existing.rs"), "fn after() {}\n").unwrap();
        fs::write(workspace.join("new file.rs"), "fn generated() {}\n").unwrap();
        fs::write(workspace.join("unrelated"), "later user edit\n").unwrap();

        assert_eq!(
            list_checkpoints(workspace).unwrap(),
            std::slice::from_ref(&saved)
        );
        let diff = checkpoint_diff(workspace, None).unwrap();
        assert!(diff.patch.contains("+fn generated()"));
        assert!(diff.patch.contains("+later user edit"));
        let selected = diff
            .files
            .into_iter()
            .filter(|file| file.path != Path::new("unrelated"))
            .collect::<Vec<_>>();
        assert_eq!(selected.len(), 2);
        let result = restore_checkpoint_changes(
            workspace,
            saved.ref_name.strip_prefix(CHECKPOINTS).unwrap(),
            &selected,
        )
        .unwrap();
        assert_eq!(result.restored, [PathBuf::from("existing.rs")]);
        assert_eq!(result.removed, [PathBuf::from("new file.rs")]);
        assert_eq!(
            fs::read_to_string(workspace.join("existing.rs")).unwrap(),
            "fn before() {}\n"
        );
        assert!(!workspace.join("new file.rs").exists());
        assert_eq!(
            fs::read_to_string(workspace.join("unrelated")).unwrap(),
            "later user edit\n"
        );
        assert_eq!(
            fs::read(workspace.join(".git/index")).unwrap(),
            index_before
        );
    }

    #[test]
    fn stale_restore_refuses_all_writes_and_state_never_enters_snapshots() {
        let repo = repository();
        let workspace = repo.path();
        fs::create_dir(workspace.join(".sisu")).unwrap();
        fs::write(workspace.join(".sisu/run.json"), "private runtime record\n").unwrap();
        fs::write(workspace.join("first.txt"), "before first\n").unwrap();
        fs::write(workspace.join("second.txt"), "before second\n").unwrap();
        git_output(git_at(workspace).args(["add", "-A"]), "stage the fixture").unwrap();
        git_output(
            git_at(workspace).args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.test",
                "commit",
                "-qm",
                "initial",
            ]),
            "commit the fixture",
        )
        .unwrap();
        let saved = checkpoint(workspace);
        fs::write(workspace.join("first.txt"), "after first\n").unwrap();
        fs::write(workspace.join("second.txt"), "after second\n").unwrap();
        fs::write(workspace.join(".sisu/run.json"), "updated runtime record\n").unwrap();
        let diff = checkpoint_diff(workspace, Some(&saved.commit_sha)).unwrap();
        assert_eq!(diff.files.len(), 2);
        assert!(!diff.patch.contains("runtime record") && !diff.patch.contains(".sisu"));
        let indexed = git_output(
            git_at(workspace).args(["ls-tree", "-r", "--name-only", &saved.commit_sha]),
            "list snapshot tree",
        )
        .unwrap();
        assert!(!git_text(&indexed.stdout).unwrap().contains(".sisu"));

        fs::write(workspace.join("second.txt"), "independent user edit\n").unwrap();
        let error =
            restore_checkpoint_changes(workspace, &saved.ref_name, &diff.files).unwrap_err();
        assert!(error.to_string().contains("changed since"));
        assert_eq!(
            fs::read_to_string(workspace.join("first.txt")).unwrap(),
            "after first\n"
        );
        assert_eq!(
            fs::read_to_string(workspace.join("second.txt")).unwrap(),
            "independent user edit\n"
        );
    }

    #[test]
    fn narrow_preview_and_digests_use_literal_paths_in_a_subdirectory() {
        let repo = repository();
        let workspace = repo.path().join("package");
        fs::create_dir(&workspace).unwrap();
        let literal = PathBuf::from("src[1].rs");
        let other = PathBuf::from("src1.rs");
        let new = PathBuf::from("new file.rs");
        fs::write(workspace.join(&literal), b"literal before\n").unwrap();
        fs::write(workspace.join(&other), b"other before\n").unwrap();
        let saved = checkpoint(&workspace);
        fs::write(workspace.join(&literal), b"literal after\n").unwrap();
        fs::write(workspace.join(&other), b"other after\n").unwrap();
        fs::write(workspace.join(&new), b"new file\n").unwrap();

        assert_eq!(
            checkpoint_file_digest(&workspace, &saved.ref_name, &literal).unwrap(),
            Some(checkpoint_digest(b"literal before\n"))
        );
        assert_eq!(
            checkpoint_file_digest(&workspace, &saved.ref_name, &new).unwrap(),
            None
        );
        let diff =
            checkpoint_diff_paths(&workspace, Some(&saved.ref_name), &[literal, new]).unwrap();
        assert!(diff.patch.contains("+literal after"));
        assert!(diff.patch.contains("+new file"));
        assert!(!diff.patch.contains("other after"));
        assert_eq!(diff.files.len(), 2);
    }
}
