//! The in-memory file trees behind `foundry_sdk::test_support::MemoryDir`.
//!
//! A tree models what Foundry relies on: parent directories must exist, a
//! write onto a directory fails, a rename replaces its target whole, an
//! advisory lock excludes, and a directory listing is of direct children.
//! It has no symbolic links and no permissions beyond "this directory refuses
//! writes"; behaviour that depends on those needs an integration test.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, ErrorKind};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::{Duration, SystemTime};

use super::{DirEntry, FileKind, Metadata};

/// Every in-memory root is a child of this directory, which no real system
/// has, so an in-memory path can never name a real file.
const MOUNT_POINT: &str = "/foundry-memory-files";

/// The modification time of an entry whose test did not set one:
/// 2026-01-01T00:00:00Z.
pub(crate) const WRITTEN_AT: Duration = Duration::from_hours(490_896);

/// What an in-memory tree reports for its space: a terabyte, all of it free.
pub(super) const SPACE: super::Space = super::Space {
    available: 1 << 40,
    total: 1 << 40,
    device: None,
};

static MOUNTS: LazyLock<RwLock<BTreeMap<u64, Arc<Tree>>>> =
    LazyLock::new(|| RwLock::new(BTreeMap::new()));

/// Mount a new empty tree and name its root.
pub(crate) fn mount() -> (u64, PathBuf) {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let root = Path::new(MOUNT_POINT).join(id.to_string());
    let tree = Tree::rooted_at(&root);
    MOUNTS
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(id, Arc::new(tree));
    (id, root)
}

pub(crate) fn unmount(id: u64) {
    MOUNTS.write().unwrap_or_else(PoisonError::into_inner).remove(&id);
}

/// The tree serving `path`, when `path` is below a mounted root.
pub(crate) fn mounted(path: &Path) -> Option<Arc<Tree>> {
    let id = path.strip_prefix(MOUNT_POINT).ok()?.components().next()?;
    let id = id.as_os_str().to_str()?.parse().ok()?;
    MOUNTS.read().unwrap_or_else(PoisonError::into_inner).get(&id).cloned()
}

#[derive(Debug, Clone)]
enum Node {
    Directory,
    File(Vec<u8>),
}

#[derive(Debug, Clone)]
struct Entry {
    node: Node,
    modified: SystemTime,
}

#[derive(Debug, Default)]
struct State {
    entries: BTreeMap<PathBuf, Entry>,
    refusing: BTreeSet<PathBuf>,
    locked: BTreeSet<PathBuf>,
}

/// One in-memory file tree.
#[derive(Debug)]
pub(crate) struct Tree {
    state: Mutex<State>,
    released: Condvar,
}

/// The errors carry no path, as the operating system's do not: a caller that
/// shows one must add it, and a test for a message that must not name a path
/// stays meaningful.
fn not_found() -> io::Error {
    io::Error::from(ErrorKind::NotFound)
}

/// `path` with `.` and `..` resolved by name; the trees have no links.
fn normal(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

impl State {
    fn put(&mut self, path: PathBuf, node: Node) {
        self.entries.insert(
            path,
            Entry {
                node,
                modified: SystemTime::UNIX_EPOCH + WRITTEN_AT,
            },
        );
    }

    fn is_dir(&self, path: &Path) -> bool {
        self.entries
            .get(path)
            .is_some_and(|entry| matches!(entry.node, Node::Directory))
    }

    /// Whether an entry may be created, replaced or removed at `path`.
    fn writable_parent(&self, path: &Path) -> io::Result<()> {
        let parent = path.parent().ok_or_else(not_found)?;
        if self.refusing.contains(parent) {
            return Err(io::Error::from(ErrorKind::PermissionDenied));
        }
        match self.entries.get(parent).map(|entry| &entry.node) {
            Some(Node::Directory) => Ok(()),
            Some(Node::File(_)) => Err(io::Error::from(ErrorKind::NotADirectory)),
            None => Err(not_found()),
        }
    }
}

impl Tree {
    fn rooted_at(root: &Path) -> Self {
        let mut state = State::default();
        state.put(root.to_owned(), Node::Directory);
        Self {
            state: Mutex::new(state),
            released: Condvar::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        let path = normal(path);
        match self.state().entries.get(&path).map(|entry| &entry.node) {
            Some(Node::File(bytes)) => Ok(bytes.clone()),
            Some(Node::Directory) => Err(io::Error::from(ErrorKind::IsADirectory)),
            None => Err(not_found()),
        }
    }

    pub(super) fn read_to_string(&self, path: &Path) -> io::Result<String> {
        String::from_utf8(self.read(path)?)
            .map_err(|error| io::Error::new(ErrorKind::InvalidData, error))
    }

    pub(super) fn write(&self, path: &Path, contents: &[u8]) -> io::Result<()> {
        let path = normal(path);
        let mut state = self.state();
        state.writable_parent(&path)?;
        if state.is_dir(&path) {
            return Err(io::Error::from(ErrorKind::IsADirectory));
        }
        state.put(path, Node::File(contents.to_vec()));
        Ok(())
    }

    pub(super) fn append(&self, path: &Path, contents: &[u8]) -> io::Result<()> {
        let key = normal(path);
        if let Some(Entry {
            node: Node::File(bytes),
            ..
        }) = self.state().entries.get_mut(&key)
        {
            bytes.extend_from_slice(contents);
            return Ok(());
        }
        self.write(path, contents)
    }

    pub(super) fn create_dir(&self, path: &Path) -> io::Result<()> {
        let path = normal(path);
        let mut state = self.state();
        state.writable_parent(&path)?;
        if state.entries.contains_key(&path) {
            return Err(io::Error::from(ErrorKind::AlreadyExists));
        }
        state.put(path, Node::Directory);
        Ok(())
    }

    pub(super) fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        let path = normal(path);
        {
            let state = self.state();
            if state.is_dir(&path) {
                return Ok(());
            }
            if state.entries.contains_key(&path) {
                return Err(io::Error::from(ErrorKind::AlreadyExists));
            }
        }
        let parent = path.parent().ok_or_else(not_found)?;
        if parent == Path::new(MOUNT_POINT) {
            return Err(not_found());
        }
        self.create_dir_all(parent)?;
        match self.create_dir(&path) {
            Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
            result => result,
        }
    }

    pub(super) fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let (from, to) = (normal(from), normal(to));
        let mut state = self.state();
        if !state.entries.contains_key(&from) {
            return Err(not_found());
        }
        state.writable_parent(&from)?;
        state.writable_parent(&to)?;
        if state.is_dir(&to) {
            return Err(io::Error::from(ErrorKind::IsADirectory));
        }
        let moved: Vec<PathBuf> =
            state.entries.keys().filter(|path| path.starts_with(&from)).cloned().collect();
        for old in moved {
            if let (Ok(rest), Some(entry)) =
                (old.strip_prefix(&from).map(Path::to_owned), state.entries.remove(&old))
            {
                let new = if rest.as_os_str().is_empty() {
                    to.clone()
                } else {
                    to.join(rest)
                };
                state.entries.insert(new, entry);
            }
        }
        Ok(())
    }

    pub(super) fn remove_file(&self, path: &Path) -> io::Result<()> {
        let path = normal(path);
        let mut state = self.state();
        if state.is_dir(&path) {
            return Err(io::Error::from(ErrorKind::IsADirectory));
        }
        if !state.entries.contains_key(&path) {
            return Err(not_found());
        }
        state.writable_parent(&path)?;
        state.entries.remove(&path);
        Ok(())
    }

    pub(super) fn remove_dir(&self, path: &Path) -> io::Result<()> {
        let path = normal(path);
        if self.read_dir(&path)?.is_empty() {
            self.remove_dir_all(&path)
        } else {
            Err(io::Error::from(ErrorKind::DirectoryNotEmpty))
        }
    }

    pub(super) fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        let path = normal(path);
        let mut state = self.state();
        if !state.is_dir(&path) {
            return Err(not_found());
        }
        state.writable_parent(&path)?;
        state.entries.retain(|entry, _| !entry.starts_with(&path));
        Ok(())
    }

    pub(super) fn metadata(&self, path: &Path) -> io::Result<Metadata> {
        let path = normal(path);
        let state = self.state();
        let entry = state.entries.get(&path).ok_or_else(not_found)?;
        Ok(Metadata {
            kind: match entry.node {
                Node::Directory => FileKind::Directory,
                Node::File(_) => FileKind::File,
            },
            len: match &entry.node {
                Node::Directory => 0,
                Node::File(bytes) => bytes.len() as u64,
            },
            modified: entry.modified,
        })
    }

    pub(super) fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        let path = normal(path);
        if self.state().entries.contains_key(&path) {
            Ok(path)
        } else {
            Err(not_found())
        }
    }

    pub(super) fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        let key = normal(path);
        let state = self.state();
        match state.entries.get(&key).map(|entry| &entry.node) {
            Some(Node::Directory) => {}
            Some(Node::File(_)) => {
                return Err(io::Error::from(ErrorKind::NotADirectory));
            }
            None => return Err(not_found()),
        }
        Ok(state
            .entries
            .iter()
            .filter(|(entry, _)| entry.parent() == Some(key.as_path()))
            .map(|(entry, found)| DirEntry {
                path: path.join(entry.file_name().unwrap_or_default()),
                kind: match found.node {
                    Node::Directory => FileKind::Directory,
                    Node::File(_) => FileKind::File,
                },
            })
            .collect())
    }

    /// Wait for the advisory lock on `path`, creating its file.
    pub(super) fn lock(&self, path: &Path) -> io::Result<()> {
        let key = normal(path);
        if self.metadata(&key).is_err() {
            self.write(&key, b"")?;
        }
        let state = self.state();
        let mut state = self
            .released
            .wait_while(state, |state| state.locked.contains(&key))
            .unwrap_or_else(PoisonError::into_inner);
        state.locked.insert(key);
        Ok(())
    }

    /// Take the advisory lock on `path` if it is free, creating its file, and
    /// report whether it was.
    pub(super) fn try_lock(&self, path: &Path) -> io::Result<bool> {
        let key = normal(path);
        if self.metadata(&key).is_err() {
            self.write(&key, b"")?;
        }
        Ok(self.state().locked.insert(key))
    }

    /// Whether the advisory lock on the file at `path` is held.
    pub(super) fn is_locked(&self, path: &Path) -> io::Result<bool> {
        self.metadata(path)?;
        Ok(self.state().locked.contains(&normal(path)))
    }

    pub(super) fn unlock(&self, path: &Path) {
        self.state().locked.remove(&normal(path));
        self.released.notify_all();
    }

    pub(crate) fn set_modified(&self, path: &Path, modified: SystemTime) -> io::Result<()> {
        let path = normal(path);
        let mut state = self.state();
        let entry = state.entries.get_mut(&path).ok_or_else(not_found)?;
        entry.modified = modified;
        Ok(())
    }

    pub(crate) fn refuse_writes(&self, directory: &Path, refuse: bool) {
        let directory = normal(directory);
        let mut state = self.state();
        if refuse {
            state.refusing.insert(directory);
        } else {
            state.refusing.remove(&directory);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{self as files, FileProbe as _};
    use crate::test_support::MemoryDir;
    use std::io::ErrorKind;

    #[test]
    fn a_write_needs_its_parent_directory() {
        let dir = MemoryDir::new();
        let path = dir.path().join("a/b.txt");
        assert_eq!(files::write(&path, "x").unwrap_err().kind(), ErrorKind::NotFound);
        files::create_dir_all(dir.path().join("a")).unwrap();
        files::write(&path, "x").unwrap();
        files::append(&path, "y").unwrap();
        assert_eq!(files::read_to_string(&path).unwrap(), "xy");
    }

    #[test]
    fn a_directory_refuses_a_write_onto_it() {
        let dir = MemoryDir::new();
        files::create_dir(dir.path().join("taken")).unwrap();
        assert!(files::write(dir.path().join("taken"), "x").is_err());
        assert!(files::rename(dir.path().join("taken"), dir.path().join("free")).is_ok());
        assert!(dir.path().join("free").is_present_dir());
    }

    #[test]
    fn a_rename_replaces_the_target_whole() {
        let dir = MemoryDir::new();
        let (new, old) = (dir.path().join("new"), dir.path().join("old"));
        files::write(&old, "a longer previous value").unwrap();
        files::write(&new, "short").unwrap();
        files::rename(&new, &old).unwrap();
        assert_eq!(files::read_to_string(&old).unwrap(), "short");
        assert!(!new.present());
    }

    #[test]
    fn a_listing_is_of_direct_children() {
        let dir = MemoryDir::new();
        files::create_dir_all(dir.path().join("sub/deep")).unwrap();
        files::write(dir.path().join("one"), "").unwrap();
        let names: Vec<_> = files::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, vec!["one", "sub"]);
    }

    #[test]
    fn two_memory_dirs_never_share_a_file_and_dropping_one_forgets_it() {
        let (a, b) = (MemoryDir::new(), MemoryDir::new());
        let path = a.path().join("f");
        files::write(&path, "a").unwrap();
        assert!(!b.path().join("f").present());
        drop(a);
        assert!(!path.present());
    }

    #[test]
    fn a_directory_told_to_refuse_writes_keeps_what_it_holds() {
        let dir = MemoryDir::new();
        let path = dir.path().join("f");
        files::write(&path, "before").unwrap();
        dir.refuse_writes(dir.path());
        assert_eq!(files::write(&path, "after").unwrap_err().kind(), ErrorKind::PermissionDenied);
        assert_eq!(files::read_to_string(&path).unwrap(), "before");
        dir.accept_writes(dir.path());
        files::write(&path, "after").unwrap();
    }

    #[test]
    fn an_exclusive_lock_admits_the_next_holder_only_once_released() {
        let dir = MemoryDir::new();
        let path = dir.path().join("store.lock");
        let held = files::lock_exclusive(&path).unwrap();
        let (acquired, waits) = std::sync::mpsc::channel();
        let contender = std::thread::spawn({
            let path = path.clone();
            move || {
                let _lock = files::lock_exclusive(&path).unwrap();
                acquired.send(()).unwrap();
            }
        });
        assert!(waits.try_recv().is_err(), "the lock is still held");
        drop(held);
        waits.recv().unwrap();
        contender.join().unwrap();
    }

    #[test]
    fn a_held_lock_is_refused_and_seen_until_it_is_dropped() {
        let dir = MemoryDir::new();
        let path = dir.path().join("daemon.lock");
        assert_eq!(files::is_locked(&path).unwrap_err().kind(), ErrorKind::NotFound);
        assert!(!path.present(), "a probe creates nothing");

        let held = files::try_lock_exclusive(&path).unwrap().expect("nobody holds it");
        files::write_synced(&path, "4242\n").unwrap();
        assert!(files::try_lock_exclusive(&path).unwrap().is_none());
        assert!(files::is_locked(&path).unwrap());
        assert_eq!(files::read_to_string(&path).unwrap(), "4242\n");

        drop(held);
        assert!(!files::is_locked(&path).unwrap());
        assert_eq!(files::read_to_string(&path).unwrap(), "4242\n");
    }

    #[test]
    fn dots_in_a_path_resolve_by_name() {
        let dir = MemoryDir::new();
        files::create_dir(dir.path().join("a")).unwrap();
        files::write(dir.path().join("f"), "x").unwrap();
        let resolved = files::canonicalize(dir.path().join("a/../f")).unwrap();
        assert_eq!(resolved, dir.path().join("f"));
        assert!(files::canonicalize(dir.path().join("missing")).is_err());
    }
}
