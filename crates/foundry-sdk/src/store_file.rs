//! Reading and replacing a store file, shared by every JSON store.

use crate::files::FileProbe as _;
use std::path::Path;

use crate::error::StoreError;
use crate::files;

fn io_at(path: &Path) -> impl FnOnce(std::io::Error) -> StoreError + '_ {
    |source| StoreError::Io {
        path: path.to_owned(),
        source,
    }
}

/// Name `path` in a JSON fault.
pub(crate) fn json_at(path: &Path) -> impl FnOnce(serde_json::Error) -> StoreError + '_ {
    |source| StoreError::Parse {
        path: path.to_owned(),
        source,
    }
}

/// The store file's text, or `None` when there is no file.
pub(crate) fn read(path: &Path) -> Result<Option<String>, StoreError> {
    if !path.present() {
        return Ok(None);
    }
    files::read_to_string(path).map(Some).map_err(io_at(path))
}

/// Replace the store file through a same-directory temp file rename, creating
/// its directory when missing.
///
/// Same directory matters: a rename across filesystems is not atomic, and a
/// store must never be observed half-written. A failed replacement leaves the
/// previous contents byte-for-byte intact.
pub(crate) fn replace(path: &Path, content: &str) -> Result<(), StoreError> {
    if let Some(parent) = path.parent() {
        files::create_dir_all(parent).map_err(io_at(parent))?;
    }
    let tmp = path.with_extension("json.tmp");
    files::write(&tmp, content).map_err(io_at(&tmp))?;
    files::rename(&tmp, path).map_err(|source| {
        // Best-effort: the save already failed and the caller is being told
        // so; all that is left is not to leave a half-written sibling on disk
        // for the next reader to trip over.
        if let Err(cleanup) = files::remove_file(&tmp) {
            tracing::warn!(
                path = %tmp.display(),
                error = %cleanup,
                "could not remove a store's temp file after a failed rename"
            );
        }
        io_at(path)(source)
    })
}
