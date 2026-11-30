use super::slicer::CodeSlice;
use std::fs::{self, Metadata};
use std::io::{self, Write};
use std::path::Path;
use std::sync::Mutex;
use tempfile::NamedTempFile;
use thiserror::Error;

// Serialize the final snapshot check and rename across callers in this process.
static PATCH_COMMIT: Mutex<()> = Mutex::new(());

#[derive(Debug, Error)]
pub enum PatchError {
    #[error("slice byte range does not match the original source")]
    InvalidSlice,
    #[error("source file changed since it was sliced")]
    StaleSource,
    #[error("could not apply source patch: {0}")]
    Io(#[from] io::Error),
}

/// Atomically replaces the slice's exact UTF-8 byte range in a regular file.
///
/// The caller supplies the complete snapshot from which the slice was made.
/// All bytes outside the range are copied verbatim.
pub fn apply_patch(
    path: impl AsRef<Path>,
    original_source: &str,
    slice: &CodeSlice<'_>,
    replacement: &str,
) -> Result<(), PatchError> {
    let range = &slice.byte_range;
    if original_source.get(range.clone()) != Some(slice.text) {
        return Err(PatchError::InvalidSlice);
    }

    let path = path.as_ref();
    let metadata = verify_snapshot(path, original_source)?;
    if replacement == slice.text {
        return Ok(());
    }

    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut patched = NamedTempFile::new_in(directory)?;
    patched.write_all(&original_source.as_bytes()[..range.start])?;
    patched.write_all(replacement.as_bytes())?;
    patched.write_all(&original_source.as_bytes()[range.end..])?;
    patched.as_file().set_permissions(metadata.permissions())?;
    patched.as_file().sync_all()?;

    let _commit = PATCH_COMMIT
        .lock()
        .map_err(|_| io::Error::other("source patch lock poisoned"))?;
    verify_snapshot(path, original_source)?;
    patched.persist(path).map_err(|error| error.error)?;
    Ok(())
}

fn verify_snapshot(path: &Path, original_source: &str) -> Result<Metadata, PatchError> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected a regular file").into());
    }
    if fs::read(path)? != original_source.as_bytes() {
        return Err(PatchError::StaleSource);
    }
    Ok(metadata)
}
