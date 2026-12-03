use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind};
use std::path::Path;

use super::RunnerError;

const LOCK_NAME: &str = "workspace.lock";

/// Exclusive lock for Sisu operations that change a workspace. The operating system releases it
/// when the guard is dropped or the process exits, so the lock file stays in place.
#[derive(Debug)]
pub struct WorkspaceLock {
    file: File,
}

impl WorkspaceLock {
    pub fn acquire(workspace: &Path) -> Result<Self, RunnerError> {
        let directory = workspace.join(".sisu");
        match fs::create_dir(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(lock_error(&directory, error)),
        }
        let state =
            fs::symlink_metadata(&directory).map_err(|error| lock_error(&directory, error))?;
        if !state.is_dir() {
            return Err(lock_error(
                &directory,
                io::Error::new(
                    ErrorKind::InvalidInput,
                    "expected a directory, not a symlink",
                ),
            ));
        }

        let path = directory.join(LOCK_NAME);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => return Err(lock_error(&path, irregular_lock())),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(lock_error(&path, error)),
        }
        let file = open_lock(&directory).map_err(|error| lock_error(&path, error))?;
        if !file
            .metadata()
            .map_err(|error| lock_error(&path, error))?
            .is_file()
        {
            return Err(lock_error(&path, irregular_lock()));
        }
        match file.try_lock() {
            Ok(()) => Ok(Self { file }),
            Err(TryLockError::WouldBlock) => Err(RunnerError::WorkspaceBusy {
                workspace: workspace.to_path_buf(),
            }),
            Err(TryLockError::Error(error)) => Err(lock_error(&path, error)),
        }
    }
}

impl Drop for WorkspaceLock {
    fn drop(&mut self) {
        // A concurrent fork can briefly inherit the open descriptor before close-on-exec.
        // Release the lock immediately even if that descriptor has not closed yet.
        let _ = self.file.unlock();
    }
}

fn irregular_lock() -> io::Error {
    io::Error::new(
        ErrorKind::InvalidInput,
        "expected a regular file, not a symlink or special file",
    )
}

fn lock_error(path: &Path, source: io::Error) -> RunnerError {
    RunnerError::WorkspaceLock {
        path: path.to_path_buf(),
        source,
    }
}

#[cfg(unix)]
fn open_lock(directory: &Path) -> io::Result<File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::OpenOptionsExt;

    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(directory)?;
    // The pinned directory descriptor keeps the open relative to the verified state directory.
    // The fixed C string and descriptor are valid for the duration of this call.
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            c"workspace.lock".as_ptr(),
            libc::O_CREAT | libc::O_RDWR | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            libc::c_uint::from(0o600_u16),
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // `openat` returned an owned descriptor. File closes it when the lock is released.
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(not(unix))]
fn open_lock(directory: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join(LOCK_NAME))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locks_are_exclusive_and_released_without_removing_the_file() {
        let workspace = tempfile::tempdir().unwrap();
        let lock = WorkspaceLock::acquire(workspace.path()).unwrap();
        assert!(matches!(
            WorkspaceLock::acquire(workspace.path()),
            Err(RunnerError::WorkspaceBusy { .. })
        ));
        drop(lock);
        assert!(workspace.path().join(".sisu").join(LOCK_NAME).is_file());
        WorkspaceLock::acquire(workspace.path()).unwrap();
    }

    #[test]
    fn rejects_directory_in_place_of_lock_file() {
        let workspace = tempfile::tempdir().unwrap();
        fs::create_dir_all(workspace.path().join(".sisu").join(LOCK_NAME)).unwrap();
        assert!(matches!(
            WorkspaceLock::acquire(workspace.path()),
            Err(RunnerError::WorkspaceLock { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinks_for_state_and_lock_file() {
        use std::os::unix::fs::symlink;

        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let state = workspace.path().join(".sisu");
        let target = outside.path().join(LOCK_NAME);
        symlink(outside.path(), &state).unwrap();
        assert!(WorkspaceLock::acquire(workspace.path()).is_err());
        assert!(!target.exists());

        fs::remove_file(&state).unwrap();
        fs::create_dir(&state).unwrap();
        symlink(&target, state.join(LOCK_NAME)).unwrap();
        assert!(WorkspaceLock::acquire(workspace.path()).is_err());
        assert!(!target.exists());
    }
}
