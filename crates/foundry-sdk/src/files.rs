//! The file gateway: every file Foundry reads or writes goes through here.
//!
//! Each function has the name and contract of its [`std::fs`] counterpart and,
//! in a production build, does nothing but call it. There is no logic here to
//! test.
//!
//! With the `test-support` feature, a path below a
//! `foundry_sdk::test_support::MemoryDir` is served from memory instead, so a
//! block, service or store can be exercised against files that never exist on
//! disk. Every `MemoryDir` has its own root and its own tree; two tests can
//! never see each other's files, and a path outside every `MemoryDir` always
//! means the real file system.

use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Seek};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod memory;

/// Route to the in-memory tree when `path` is below a `MemoryDir`.
macro_rules! in_memory {
    ($path:expr, $tree:ident => $served:expr) => {
        #[cfg(any(test, feature = "test-support"))]
        if let Some($tree) = memory::mounted($path) {
            return $served;
        }
    };
}

/// What kind of entry a path names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    /// A regular file.
    File,
    /// A directory.
    Directory,
    /// A symbolic link, reported only where links are not followed.
    Symlink,
    /// A socket, pipe or device.
    Other,
}

impl FileKind {
    /// Whether this is a directory.
    #[must_use]
    pub fn is_dir(self) -> bool {
        self == Self::Directory
    }

    /// Whether this is a regular file.
    #[must_use]
    pub fn is_file(self) -> bool {
        self == Self::File
    }

    /// Whether this is a symbolic link.
    #[must_use]
    pub fn is_symlink(self) -> bool {
        self == Self::Symlink
    }
}

impl From<std::fs::FileType> for FileKind {
    fn from(kind: std::fs::FileType) -> Self {
        if kind.is_symlink() {
            Self::Symlink
        } else if kind.is_dir() {
            Self::Directory
        } else if kind.is_file() {
            Self::File
        } else {
            Self::Other
        }
    }
}

/// The facts about an entry that Foundry uses.
#[derive(Debug, Clone, Copy)]
pub struct Metadata {
    kind: FileKind,
    len: u64,
    modified: SystemTime,
}

impl Metadata {
    fn from_std(metadata: &std::fs::Metadata) -> io::Result<Self> {
        Ok(Self {
            kind: metadata.file_type().into(),
            len: metadata.len(),
            modified: metadata.modified()?,
        })
    }

    /// Size in bytes.
    #[must_use]
    #[allow(
        clippy::len_without_is_empty,
        reason = "mirrors std::fs::Metadata, which has no is_empty"
    )]
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether the entry is a directory.
    #[must_use]
    pub fn is_dir(&self) -> bool {
        self.kind.is_dir()
    }

    /// Whether the entry is a regular file.
    #[must_use]
    pub fn is_file(&self) -> bool {
        self.kind.is_file()
    }

    /// When the entry last changed.
    ///
    /// # Errors
    ///
    /// None: reading the metadata already found it. The signature is that of
    /// [`std::fs::Metadata::modified`].
    pub fn modified(&self) -> io::Result<SystemTime> {
        Ok(self.modified)
    }
}

/// One entry of a directory listing.
#[derive(Debug, Clone)]
pub struct DirEntry {
    path: PathBuf,
    kind: FileKind,
}

impl DirEntry {
    /// The entry's full path.
    #[must_use]
    pub fn path(&self) -> PathBuf {
        self.path.clone()
    }

    /// The entry's name within the listed directory.
    #[must_use]
    pub fn file_name(&self) -> OsString {
        self.path.file_name().map_or_default(OsStr::to_os_string)
    }

    /// The entry's kind, without following a symbolic link.
    ///
    /// # Errors
    ///
    /// None: the listing already read it. The signature is that of
    /// [`std::fs::DirEntry::file_type`].
    pub fn file_type(&self) -> io::Result<FileKind> {
        Ok(self.kind)
    }

    /// The entry's metadata, without following a symbolic link.
    ///
    /// # Errors
    ///
    /// As [`symlink_metadata`].
    pub fn metadata(&self) -> io::Result<Metadata> {
        symlink_metadata(&self.path)
    }
}

/// A readable, seekable open file.
pub trait ReadSeek: Read + Seek + Send {}
impl<T: Read + Seek + Send> ReadSeek for T {}

/// As [`std::fs::read`].
///
/// # Errors
///
/// As [`std::fs::read`].
pub fn read(path: impl AsRef<Path>) -> io::Result<Vec<u8>> {
    let path = path.as_ref();
    in_memory!(path, tree => tree.read(path));
    std::fs::read(path)
}

/// As [`std::fs::read_to_string`].
///
/// # Errors
///
/// As [`std::fs::read_to_string`].
pub fn read_to_string(path: impl AsRef<Path>) -> io::Result<String> {
    let path = path.as_ref();
    in_memory!(path, tree => tree.read_to_string(path));
    std::fs::read_to_string(path)
}

/// As [`std::fs::File::open`], for reading.
///
/// # Errors
///
/// As [`std::fs::File::open`].
pub fn open(path: impl AsRef<Path>) -> io::Result<Box<dyn ReadSeek>> {
    let path = path.as_ref();
    in_memory!(path, tree => {
        tree.read(path).map(|bytes| Box::new(io::Cursor::new(bytes)) as Box<dyn ReadSeek>)
    });
    Ok(Box::new(std::fs::File::open(path)?))
}

/// As [`std::fs::write`].
///
/// # Errors
///
/// As [`std::fs::write`].
pub fn write(path: impl AsRef<Path>, contents: impl AsRef<[u8]>) -> io::Result<()> {
    let path = path.as_ref();
    in_memory!(path, tree => tree.write(path, contents.as_ref()));
    std::fs::write(path, contents)
}

/// Write `contents` and flush them to the device before returning, so a
/// following [`rename`] never exposes a file whose bytes a crash could lose.
///
/// # Errors
///
/// As [`std::fs::write`] and [`std::fs::File::sync_all`].
pub fn write_synced(path: impl AsRef<Path>, contents: impl AsRef<[u8]>) -> io::Result<()> {
    use std::io::Write as _;
    let path = path.as_ref();
    in_memory!(path, tree => tree.write(path, contents.as_ref()));
    let mut file = std::fs::File::create(path)?;
    file.write_all(contents.as_ref())?;
    file.sync_all()
}

/// Append `contents` to `path`, creating the file when it is missing.
///
/// # Errors
///
/// As [`std::fs::OpenOptions::open`] and [`std::io::Write::write_all`].
pub fn append(path: impl AsRef<Path>, contents: impl AsRef<[u8]>) -> io::Result<()> {
    use std::io::Write as _;
    let path = path.as_ref();
    in_memory!(path, tree => tree.append(path, contents.as_ref()));
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(contents.as_ref())?;
    file.flush()
}

/// As [`std::fs::create_dir`].
///
/// # Errors
///
/// As [`std::fs::create_dir`].
pub fn create_dir(path: impl AsRef<Path>) -> io::Result<()> {
    let path = path.as_ref();
    in_memory!(path, tree => tree.create_dir(path));
    std::fs::create_dir(path)
}

/// As [`create_dir`], for a directory only its owner may enter (mode `0o700`
/// on Unix), such as scratch under a shared temporary directory.
///
/// # Errors
///
/// As [`std::fs::create_dir`].
pub fn create_private_dir(path: impl AsRef<Path>) -> io::Result<()> {
    let path = path.as_ref();
    in_memory!(path, tree => tree.create_dir(path));
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        std::fs::DirBuilder::new().mode(0o700).create(path)
    }
    #[cfg(not(unix))]
    std::fs::create_dir(path)
}

/// As [`std::fs::create_dir_all`].
///
/// # Errors
///
/// As [`std::fs::create_dir_all`].
pub fn create_dir_all(path: impl AsRef<Path>) -> io::Result<()> {
    let path = path.as_ref();
    in_memory!(path, tree => tree.create_dir_all(path));
    std::fs::create_dir_all(path)
}

/// As [`std::fs::rename`].
///
/// # Errors
///
/// As [`std::fs::rename`].
pub fn rename(from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<()> {
    let (from, to) = (from.as_ref(), to.as_ref());
    in_memory!(from, tree => tree.rename(from, to));
    std::fs::rename(from, to)
}

/// As [`std::fs::remove_file`].
///
/// # Errors
///
/// As [`std::fs::remove_file`].
pub fn remove_file(path: impl AsRef<Path>) -> io::Result<()> {
    let path = path.as_ref();
    in_memory!(path, tree => tree.remove_file(path));
    std::fs::remove_file(path)
}

/// As [`std::fs::remove_dir`].
///
/// # Errors
///
/// As [`std::fs::remove_dir`].
pub fn remove_dir(path: impl AsRef<Path>) -> io::Result<()> {
    let path = path.as_ref();
    in_memory!(path, tree => tree.remove_dir(path));
    std::fs::remove_dir(path)
}

/// As [`std::fs::remove_dir_all`].
///
/// # Errors
///
/// As [`std::fs::remove_dir_all`].
pub fn remove_dir_all(path: impl AsRef<Path>) -> io::Result<()> {
    let path = path.as_ref();
    in_memory!(path, tree => tree.remove_dir_all(path));
    std::fs::remove_dir_all(path)
}

/// As [`std::fs::metadata`].
///
/// # Errors
///
/// As [`std::fs::metadata`].
pub fn metadata(path: impl AsRef<Path>) -> io::Result<Metadata> {
    let path = path.as_ref();
    in_memory!(path, tree => tree.metadata(path));
    Metadata::from_std(&std::fs::metadata(path)?)
}

/// As [`std::fs::symlink_metadata`].
///
/// # Errors
///
/// As [`std::fs::symlink_metadata`].
pub fn symlink_metadata(path: impl AsRef<Path>) -> io::Result<Metadata> {
    let path = path.as_ref();
    in_memory!(path, tree => tree.metadata(path));
    Metadata::from_std(&std::fs::symlink_metadata(path)?)
}

/// As [`std::fs::canonicalize`].
///
/// # Errors
///
/// As [`std::fs::canonicalize`].
pub fn canonicalize(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    let path = path.as_ref();
    in_memory!(path, tree => tree.canonicalize(path));
    std::fs::canonicalize(path)
}

/// As [`std::fs::read_dir`].
///
/// # Errors
///
/// As [`std::fs::read_dir`]. An entry that cannot be read is an `Err` item.
pub fn read_dir(
    path: impl AsRef<Path>,
) -> io::Result<Box<dyn Iterator<Item = io::Result<DirEntry>> + Send>> {
    let path = path.as_ref();
    in_memory!(path, tree => {
        tree.read_dir(path).map(|entries| {
            Box::new(entries.into_iter().map(Ok))
                as Box<dyn Iterator<Item = io::Result<DirEntry>> + Send>
        })
    });
    Ok(Box::new(std::fs::read_dir(path)?.map(|entry| {
        let entry = entry?;
        Ok(DirEntry {
            path: entry.path(),
            kind: entry.file_type()?.into(),
        })
    })))
}

/// The space on the file system holding a path.
#[derive(Debug, Clone, Copy)]
pub struct Space {
    /// Bytes an unprivileged process can still use.
    pub available: u64,
    /// The file system's size in bytes.
    pub total: u64,
    /// The device number, where the platform has one.
    pub device: Option<u64>,
}

/// Measure the file system holding `path`.
///
/// # Errors
///
/// Fails when `path` does not exist or cannot be measured.
pub fn space(path: impl AsRef<Path>) -> io::Result<Space> {
    let path = path.as_ref();
    in_memory!(path, tree => tree.metadata(path).map(|_| memory::SPACE));
    Ok(Space {
        available: fs2::available_space(path)?,
        total: fs2::total_space(path)?,
        device: device_of(path),
    })
}

#[cfg(unix)]
fn device_of(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata(path).ok().map(|metadata| metadata.dev())
}

#[cfg(not(unix))]
fn device_of(_path: &Path) -> Option<u64> {
    None
}

/// What [`FileProbe`] adds to [`Path`]: the questions `Path` answers about the
/// file system, asked through the gateway.
pub trait FileProbe {
    /// As [`Path::exists`].
    fn present(&self) -> bool;
    /// As [`Path::is_file`].
    fn is_present_file(&self) -> bool;
    /// As [`Path::is_dir`].
    fn is_present_dir(&self) -> bool;
    /// As [`Path::canonicalize`].
    ///
    /// # Errors
    ///
    /// As [`Path::canonicalize`].
    fn resolved(&self) -> io::Result<PathBuf>;
}

impl FileProbe for Path {
    fn present(&self) -> bool {
        metadata(self).is_ok()
    }

    fn is_present_file(&self) -> bool {
        metadata(self).is_ok_and(|found| found.is_file())
    }

    fn is_present_dir(&self) -> bool {
        metadata(self).is_ok_and(|found| found.is_dir())
    }

    fn resolved(&self) -> io::Result<PathBuf> {
        canonicalize(self)
    }
}

/// An exclusive advisory lock, held until it is dropped.
#[derive(Debug)]
pub struct ExclusiveLock {
    held: HeldLock,
    path: PathBuf,
}

#[derive(Debug)]
enum HeldLock {
    Disk(std::fs::File),
    #[cfg(any(test, feature = "test-support"))]
    Memory(std::sync::Arc<memory::Tree>),
}

/// Wait for the exclusive advisory lock on `path`, creating the lock file when
/// it is missing.
///
/// # Errors
///
/// Fails when the lock file cannot be opened or locked.
pub fn lock_exclusive(path: impl AsRef<Path>) -> io::Result<ExclusiveLock> {
    use fs2::FileExt as _;
    let path = path.as_ref();
    in_memory!(path, tree => {
        tree.lock(path)?;
        Ok(ExclusiveLock { held: HeldLock::Memory(tree), path: path.to_owned() })
    });
    let file = lock_file(path)?;
    file.lock_exclusive()?;
    Ok(ExclusiveLock {
        held: HeldLock::Disk(file),
        path: path.to_owned(),
    })
}

/// Take the exclusive advisory lock on `path` if nobody holds it, creating the
/// lock file when it is missing. `None` when it is held elsewhere. Neither
/// outcome changes what the file holds.
///
/// To record something in the file, write it in place ([`write()`] or
/// [`write_synced`]): a [`rename`] onto it would leave the lock on a file that
/// `path` no longer names.
///
/// # Errors
///
/// Fails when the lock file cannot be opened or locked.
pub fn try_lock_exclusive(path: impl AsRef<Path>) -> io::Result<Option<ExclusiveLock>> {
    let path = path.as_ref();
    in_memory!(path, tree => {
        Ok(tree.try_lock(path)?.then(|| ExclusiveLock {
            held: HeldLock::Memory(tree.clone()),
            path: path.to_owned(),
        }))
    });
    let file = lock_file(path)?;
    // Called through the trait path: newer std has inherent `File` lock
    // methods with different signatures.
    match fs2::FileExt::try_lock_exclusive(&file) {
        Ok(()) => Ok(Some(ExclusiveLock {
            held: HeldLock::Disk(file),
            path: path.to_owned(),
        })),
        Err(error) if is_contended(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Whether somebody holds the exclusive advisory lock on `path`. A read-only
/// probe: it never creates the file.
///
/// # Errors
///
/// Fails when the file is missing or cannot be probed.
pub fn is_locked(path: impl AsRef<Path>) -> io::Result<bool> {
    let path = path.as_ref();
    in_memory!(path, tree => tree.is_locked(path));
    let file = std::fs::File::open(path)?;
    match fs2::FileExt::try_lock_shared(&file) {
        Ok(()) => {
            // Best-effort: the probe's shared lock is released when `file`
            // drops anyway; an explicit unlock failure changes nothing.
            if let Err(error) = fs2::FileExt::unlock(&file) {
                tracing::debug!(path = %path.display(), %error, "releasing a lock probe failed");
            }
            Ok(false)
        }
        Err(error) if is_contended(&error) => Ok(true),
        Err(error) => Err(error),
    }
}

/// Open a lock file as it is, creating it when it is missing.
fn lock_file(path: &Path) -> io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
}

fn is_contended(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::WouldBlock
        || error.raw_os_error() == fs2::lock_contended_error().raw_os_error()
}

impl ExclusiveLock {
    /// The lock file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ExclusiveLock {
    /// Release the lock explicitly rather than relying on the descriptor
    /// closing. A `flock` belongs to the open file description, and a child
    /// process spawned on another thread holds a duplicate of every descriptor
    /// between its fork and its exec (close-on-exec only takes effect at the
    /// exec). Closing ours then leaves the lock held until that child execs;
    /// `LOCK_UN` frees it at once, whoever shares the description.
    fn drop(&mut self) {
        match &self.held {
            HeldLock::Disk(file) => {
                // Best-effort: Drop cannot return a Result, so a failed unlock
                // can only be absorbed here. It is still worth a warn: a stuck
                // advisory lock blocks the next mutation.
                if let Err(error) = fs2::FileExt::unlock(file) {
                    tracing::warn!(
                        path = %self.path.display(),
                        %error,
                        "failed to release an advisory file lock"
                    );
                }
            }
            #[cfg(any(test, feature = "test-support"))]
            HeldLock::Memory(tree) => tree.unlock(&self.path),
        }
    }
}

/// The same functions for async callers. Each runs its blocking counterpart
/// on the blocking pool, as `tokio::fs` does.
pub mod nonblocking {
    use std::io;
    use std::path::{Path, PathBuf};

    async fn off_thread<T: Send + 'static>(
        work: impl FnOnce() -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        tokio::task::spawn_blocking(work).await.map_err(io::Error::other)?
    }

    /// As [`super::read`].
    ///
    /// # Errors
    ///
    /// As [`super::read`].
    pub async fn read(path: impl AsRef<Path>) -> io::Result<Vec<u8>> {
        let path: PathBuf = path.as_ref().to_owned();
        off_thread(move || super::read(path)).await
    }

    /// As [`super::read_to_string`].
    ///
    /// # Errors
    ///
    /// As [`super::read_to_string`].
    pub async fn read_to_string(path: impl AsRef<Path>) -> io::Result<String> {
        let path = path.as_ref().to_owned();
        off_thread(move || super::read_to_string(path)).await
    }

    /// As [`super::write`].
    ///
    /// # Errors
    ///
    /// As [`super::write`].
    pub async fn write(path: impl AsRef<Path>, contents: impl AsRef<[u8]>) -> io::Result<()> {
        let path = path.as_ref().to_owned();
        let contents = contents.as_ref().to_owned();
        off_thread(move || super::write(path, contents)).await
    }

    /// As [`super::create_dir_all`].
    ///
    /// # Errors
    ///
    /// As [`super::create_dir_all`].
    pub async fn create_dir_all(path: impl AsRef<Path>) -> io::Result<()> {
        let path = path.as_ref().to_owned();
        off_thread(move || super::create_dir_all(path)).await
    }

    /// As [`super::canonicalize`].
    ///
    /// # Errors
    ///
    /// As [`super::canonicalize`].
    pub async fn canonicalize(path: impl AsRef<Path>) -> io::Result<PathBuf> {
        let path = path.as_ref().to_owned();
        off_thread(move || super::canonicalize(path)).await
    }

    /// As [`super::rename`].
    ///
    /// # Errors
    ///
    /// As [`super::rename`].
    pub async fn rename(from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<()> {
        let (from, to) = (from.as_ref().to_owned(), to.as_ref().to_owned());
        off_thread(move || super::rename(from, to)).await
    }

    /// As [`super::remove_file`].
    ///
    /// # Errors
    ///
    /// As [`super::remove_file`].
    pub async fn remove_file(path: impl AsRef<Path>) -> io::Result<()> {
        let path = path.as_ref().to_owned();
        off_thread(move || super::remove_file(path)).await
    }
}

#[cfg(test)]
mod tests {
    use super::{is_locked, lock_exclusive, try_lock_exclusive, write_synced};

    /// The one thing the in-memory lock cannot show: that the operating
    /// system's lock behaves as the in-memory one does.
    #[test]
    #[ignore = "integration: a real advisory lock"]
    fn a_real_lock_is_refused_seen_and_released_and_leaves_the_file_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.lock");
        assert!(is_locked(&path).is_err(), "nothing to probe");
        assert!(!path.exists(), "a probe creates nothing");

        let held = try_lock_exclusive(&path).unwrap().expect("nobody holds it");
        write_synced(&path, "4242\n").unwrap();
        assert!(try_lock_exclusive(&path).unwrap().is_none(), "writing in place keeps the lock");
        assert!(is_locked(&path).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "4242\n");

        drop(held);
        assert!(!is_locked(&path).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "4242\n");
        let waited = lock_exclusive(&path).unwrap();
        assert!(try_lock_exclusive(&path).unwrap().is_none(), "both ways take the same lock");
        assert_eq!(waited.path(), path);
    }
}
