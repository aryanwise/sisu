//! Validates and stages the full workspace files returned for a milestone.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tempfile::NamedTempFile;

use super::validator::{make_code_slice, normalize_safe_relative_path};
use super::{AppliedPatch, SafePatchError, SafePatcher, detect_lazy_truncation, validate_syntax};
use crate::models::FileWrite;
use crate::repair::tree_sitter::{PatchError, apply_patch};
use crate::state::AgentsRules;

static COMMIT: Mutex<()> = Mutex::new(());

pub(super) struct WriteCandidate<'a> {
    pub(super) path: PathBuf,
    pub(super) before: Option<&'a str>,
    pub(super) after: &'a str,
    pub(super) syntax_checked: bool,
}

impl SafePatcher {
    /// Validates every proposed file before modifying the workspace. Existing files are
    /// replaced atomically against `expected`, the complete sources sent to the generator.
    /// New files are created without overwriting an entry that appeared after validation.
    pub fn apply_generated_files(
        &self,
        workspace: &Path,
        agents: &AgentsRules,
        files: &[FileWrite],
        expected: &HashMap<PathBuf, String>,
        mut observe: impl FnMut(&Path, Option<&str>, &str),
    ) -> Result<Vec<AppliedPatch>, SafePatchError> {
        self.try_apply_generated_files(workspace, agents, files, expected, |path, before, after| {
            observe(path, before, after);
            Ok(())
        })
    }

    pub(crate) fn try_apply_generated_files(
        &self,
        workspace: &Path,
        agents: &AgentsRules,
        files: &[FileWrite],
        expected: &HashMap<PathBuf, String>,
        mut observe: impl FnMut(&Path, Option<&str>, &str) -> Result<(), SafePatchError>,
    ) -> Result<Vec<AppliedPatch>, SafePatchError> {
        if files.is_empty() {
            return Err(SafePatchError::EmptyWriteSet);
        }
        let root = workspace
            .canonicalize()
            .map_err(|error| io_error(workspace, error))?;
        let mut paths = HashSet::new();
        let mut candidates = Vec::with_capacity(files.len());
        for file in files {
            let path = normalize_safe_relative_path(&file.path)?;
            if let Some(rule) = agents.matching_rule(&path) {
                return Err(SafePatchError::RestrictedPath {
                    path,
                    rule: rule.to_owned(),
                });
            }
            if !paths.insert(path.clone()) {
                return Err(SafePatchError::DuplicateWrite { path });
            }
            let before = expected.get(&path).map(String::as_str);
            ensure_snapshot(&root, &path, before)?;
            if let Some(violation) =
                detect_lazy_truncation(&path, before.unwrap_or(""), &file.content)
            {
                return Err(SafePatchError::LazyTruncation {
                    file: path,
                    line: violation.line_number,
                    line_text: violation.line_text,
                    reason: violation.reason,
                });
            }
            let syntax_checked = validate_syntax(&root.join(&path), &path, &file.content)?;
            candidates.push(WriteCandidate {
                path,
                before,
                after: &file.content,
                syntax_checked,
            });
        }
        for candidate in &candidates {
            if let Some(parent) = candidate
                .path
                .ancestors()
                .skip(1)
                .find(|path| paths.contains(*path))
            {
                return Err(SafePatchError::ConflictingWrite {
                    path: parent.to_owned(),
                });
            }
        }

        candidates.retain(|candidate| candidate.before != Some(candidate.after));
        for candidate in &candidates {
            observe(&candidate.path, candidate.before, candidate.after)?;
        }
        commit_candidates(&root, candidates)
    }
}

pub(super) fn commit_candidates(
    root: &Path,
    candidates: Vec<WriteCandidate<'_>>,
) -> Result<Vec<AppliedPatch>, SafePatchError> {
    let _commit = COMMIT
        .lock()
        .map_err(|_| io_error(root, io::Error::other("file edit commit lock poisoned")))?;
    // Catch changes during validation or observation before the first write.
    for candidate in &candidates {
        ensure_snapshot(root, &candidate.path, candidate.before)?;
    }
    let mut created_dirs = Vec::new();
    for (index, candidate) in candidates.iter().enumerate() {
        if let Err(cause) = write_candidate(root, candidate, &mut created_dirs) {
            return Err(rollback(root, &candidates[..index], &created_dirs, cause));
        }
    }
    Ok(candidates
        .into_iter()
        .map(|candidate| AppliedPatch {
            file: candidate.path,
            bytes_before: candidate.before.map_or(0, str::len),
            bytes_after: candidate.after.len(),
            syntax_checked: candidate.syntax_checked,
        })
        .collect())
}

fn io_error(path: &Path, source: io::Error) -> SafePatchError {
    SafePatchError::Io {
        path: path.to_owned(),
        source,
    }
}

fn parent_dirs(root: &Path, path: &Path) -> Vec<PathBuf> {
    let mut parents: Vec<_> = path
        .ancestors()
        .skip(1)
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(|parent| root.join(parent))
        .collect();
    parents.reverse();
    parents
}

fn target_metadata(root: &Path, path: &Path) -> Result<Option<fs::Metadata>, SafePatchError> {
    for parent in parent_dirs(root, path) {
        match fs::symlink_metadata(&parent) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Err(SafePatchError::PathEscape { path: path.into() }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io_error(&parent, error)),
        }
    }
    let target = root.join(path);
    match fs::symlink_metadata(&target) {
        Ok(metadata) if metadata.is_file() => Ok(Some(metadata)),
        Ok(_) => Err(SafePatchError::PathEscape { path: path.into() }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error(&target, error)),
    }
}

fn ensure_snapshot(root: &Path, path: &Path, expected: Option<&str>) -> Result<(), SafePatchError> {
    match (target_metadata(root, path)?, expected) {
        (None, None) => Ok(()),
        (Some(_), None) => Err(SafePatchError::MissingSourceSnapshot { path: path.into() }),
        (Some(metadata), Some(source)) if metadata.len() == source.len() as u64 => {
            let target = root.join(path);
            let mut current = Vec::with_capacity(source.len());
            fs::File::open(&target)
                .and_then(|file| file.take(source.len() as u64 + 1).read_to_end(&mut current))
                .map_err(|error| io_error(&target, error))?;
            if current == source.as_bytes() {
                Ok(())
            } else {
                Err(PatchError::StaleSource.into())
            }
        }
        _ => Err(PatchError::StaleSource.into()),
    }
}

fn write_candidate(
    root: &Path,
    candidate: &WriteCandidate<'_>,
    created_dirs: &mut Vec<PathBuf>,
) -> Result<(), SafePatchError> {
    let target = root.join(&candidate.path);
    ensure_snapshot(root, &candidate.path, candidate.before)?;
    if let Some(before) = candidate.before {
        let slice = make_code_slice(before, 0..before.len());
        apply_patch(&target, before, &slice, candidate.after)?;
    } else {
        for parent in parent_dirs(root, &candidate.path) {
            match fs::create_dir(&parent) {
                Ok(()) => created_dirs.push(parent),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    let metadata =
                        fs::symlink_metadata(&parent).map_err(|error| io_error(&parent, error))?;
                    if !metadata.is_dir() {
                        return Err(SafePatchError::PathEscape {
                            path: candidate.path.clone(),
                        });
                    }
                }
                Err(error) => return Err(io_error(&parent, error)),
            }
        }
        let parent = target.parent().expect("target has a workspace parent");
        let mut temp = NamedTempFile::new_in(parent).map_err(|error| io_error(&target, error))?;
        temp.write_all(candidate.after.as_bytes())
            .and_then(|_| temp.as_file().sync_all())
            .map_err(|error| io_error(&target, error))?;
        temp.persist_noclobber(&target)
            .map_err(|error| io_error(&target, error.error))?;
    }
    Ok(())
}

fn rollback(
    root: &Path,
    applied: &[WriteCandidate<'_>],
    created_dirs: &[PathBuf],
    cause: SafePatchError,
) -> SafePatchError {
    let mut problems = Vec::new();
    for candidate in applied.iter().rev() {
        let target = root.join(&candidate.path);
        let restored =
            ensure_snapshot(root, &candidate.path, Some(candidate.after)).and_then(|()| {
                match candidate.before {
                    Some(before) => {
                        let slice = make_code_slice(candidate.after, 0..candidate.after.len());
                        apply_patch(&target, candidate.after, &slice, before).map_err(Into::into)
                    }
                    None => fs::remove_file(&target).map_err(|error| io_error(&target, error)),
                }
            });
        if let Err(error) = restored {
            problems.push(format!("{} ({error})", candidate.path.display()));
        }
    }
    for dir in created_dirs.iter().rev() {
        if let Err(error) = fs::remove_dir(dir)
            && error.kind() != io::ErrorKind::NotFound
        {
            problems.push(format!("{} ({error})", dir.display()));
        }
    }
    if problems.is_empty() {
        cause
    } else {
        SafePatchError::RollbackFailed {
            cause: Box::new(cause),
            rollback: problems.join(", "),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &str, content: &str) -> FileWrite {
        FileWrite {
            path: path.into(),
            content: content.into(),
        }
    }

    #[test]
    fn creates_and_replaces_files_with_exact_contents_and_preview_snapshots() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("lib.rs"), "fn before() {}\n").unwrap();
        let files = [
            write("lib.rs", "fn after() {}\n"),
            write("src/new.rs", "pub fn new() {}\n"),
        ];
        let mut observed = Vec::new();
        let applied = SafePatcher::new()
            .apply_generated_files(
                root.path(),
                &AgentsRules::default(),
                &files,
                &HashMap::from([(PathBuf::from("lib.rs"), "fn before() {}\n".into())]),
                |p, from, to| {
                    observed.push((p.to_owned(), from.map(str::to_owned), to.to_owned()));
                },
            )
            .unwrap();
        assert_eq!(applied.len(), 2);
        assert!(applied.iter().all(|edit| edit.syntax_checked));
        assert_eq!(observed[0].1.as_deref(), Some("fn before() {}\n"));
        assert_eq!(observed[1].1, None);
        for file in files {
            assert_eq!(
                fs::read_to_string(root.path().join(file.path)).unwrap(),
                file.content
            );
        }
    }

    #[test]
    fn rejects_the_batch_before_changes_on_invalid_syntax_or_protected_paths() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("main.rs"), "fn main() {}\n").unwrap();
        let rules = AgentsRules::parse("## Do Not Touch\n- `private/**`\n");
        for invalid in [
            write("bad.rs", "fn invalid( {}"),
            write("../outside.rs", "fn sibling() {}"),
            write(".git/config", "changed"),
            write("Cargo.lock", "generated lockfile"),
            write("requirements-sisu.txt", "generated dependency metadata"),
            write("private/settings.rs", "fn restricted() {}"),
            write("./src/new.rs", "fn duplicate() {}"),
            write("src/new.rs/child.rs", "fn collision() {}"),
        ] {
            let batch = [
                write("main.rs", "fn main() { println!(\"edited\"); }\n"),
                write("src/new.rs", "fn f() {}\n"),
                invalid,
            ];
            assert!(
                SafePatcher::new()
                    .apply_generated_files(
                        root.path(),
                        &rules,
                        &batch,
                        &HashMap::from([(PathBuf::from("main.rs"), "fn main() {}\n".into())]),
                        |_, _, _| {},
                    )
                    .is_err()
            );
            assert_eq!(
                fs::read_to_string(root.path().join("main.rs")).unwrap(),
                "fn main() {}\n"
            );
            assert!(!root.path().join("src").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn rejects_a_symlink_ancestor_for_a_new_file() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("link")).unwrap();
        let result = SafePatcher::new().apply_generated_files(
            root.path(),
            &AgentsRules::default(),
            &[write("link/new.rs", "fn outside() {}\n")],
            &HashMap::new(),
            |_, _, _| {},
        );
        assert!(matches!(result, Err(SafePatchError::PathEscape { .. })));
        assert!(!outside.path().join("new.rs").exists());
    }

    #[test]
    fn refuses_concurrent_edit_before_committing_any_proposal() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("lib.rs");
        fs::write(&path, "fn before() {}\n").unwrap();
        let result = SafePatcher::new().apply_generated_files(
            root.path(),
            &AgentsRules::default(),
            &[
                write("new.rs", "fn new() {}\n"),
                write("lib.rs", "fn after() {}\n"),
            ],
            &HashMap::from([(PathBuf::from("lib.rs"), "fn before() {}\n".into())]),
            |_, _, _| fs::write(&path, "fn manual_edit() {}\n").unwrap(),
        );
        assert!(matches!(
            result,
            Err(SafePatchError::AtomicWrite(PatchError::StaleSource))
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), "fn manual_edit() {}\n");
        assert!(!root.path().join("new.rs").exists());
    }

    #[test]
    fn refuses_snapshot_that_changed_while_the_model_generated() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("lib.rs");
        fs::write(&path, "fn edited() {}\n").unwrap();
        let result = SafePatcher::new().apply_generated_files(
            root.path(),
            &AgentsRules::default(),
            &[write("lib.rs", "fn proposal() {}\n")],
            &HashMap::from([(PathBuf::from("lib.rs"), "fn before() {}\n".into())]),
            |_, _, _| panic!("a stale proposal should not be observed"),
        );
        assert!(matches!(
            result,
            Err(SafePatchError::AtomicWrite(PatchError::StaleSource))
        ));
        assert_eq!(fs::read_to_string(path).unwrap(), "fn edited() {}\n");
    }

    #[test]
    fn refuses_to_overwrite_a_file_omitted_from_the_model_context() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("lib.rs");
        fs::write(&path, [0xff]).unwrap();
        let result = SafePatcher::new().apply_generated_files(
            root.path(),
            &AgentsRules::default(),
            &[write("lib.rs", "fn proposal() {}\n")],
            &HashMap::new(),
            |_, _, _| panic!("a proposal without a snapshot should not be observed"),
        );
        assert!(matches!(
            result,
            Err(SafePatchError::MissingSourceSnapshot { .. })
        ));
        assert_eq!(fs::read(path).unwrap(), [0xff]);
    }
}
