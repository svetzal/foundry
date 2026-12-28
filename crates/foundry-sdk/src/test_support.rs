//! Helpers for tests, gated behind the `test-support` feature: files that
//! exist only in memory for the suite that runs on every build, and real
//! files for the integration suite.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::files::memory;

pub mod memory_git;

pub use memory_git::MemoryGit;

/// A directory that exists only in memory, for the lifetime of this value.
///
/// Everything that reaches files through [`crate::files`] works below
/// [`path`](Self::path) without touching the disk. A child process cannot see
/// it: a test that needs a real tool to read the files is an integration test
/// and needs a real temporary directory.
#[derive(Debug)]
pub struct MemoryDir {
    id: u64,
    root: PathBuf,
}

impl MemoryDir {
    /// A new, empty directory.
    #[must_use]
    #[allow(
        clippy::new_without_default,
        reason = "creating one mounts it; that should read as an action, not a default value"
    )]
    pub fn new() -> Self {
        let (id, root) = memory::mount();
        Self { id, root }
    }

    /// The directory's path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.root
    }

    /// Keep the directory for the rest of the test process and return its path,
    /// for a fixture whose owner only has room for a path.
    #[must_use]
    pub fn keep(self) -> PathBuf {
        let root = self.root.clone();
        std::mem::forget(self);
        root
    }

    /// Fail every write directly inside `directory` with a permission error.
    pub fn refuse_writes(&self, directory: &Path) {
        if let Some(tree) = memory::mounted(directory) {
            tree.refuse_writes(directory, true);
        }
    }

    /// Undo [`refuse_writes`](Self::refuse_writes).
    pub fn accept_writes(&self, directory: &Path) {
        if let Some(tree) = memory::mounted(directory) {
            tree.refuse_writes(directory, false);
        }
    }
}

/// One empty file that exists only in memory, until the test process ends: a
/// fixture can hand its path to a service and drop the value.
#[derive(Debug)]
pub struct MemoryFile {
    path: PathBuf,
}

impl MemoryFile {
    /// A new, empty file in a directory of its own.
    #[must_use]
    #[allow(
        clippy::new_without_default,
        reason = "creating one mounts it; that should read as an action, not a default value"
    )]
    pub fn new() -> Self {
        let path = MemoryDir::new().keep().join("file");
        #[allow(
            clippy::expect_used,
            reason = "the directory was mounted empty one line above and refuses nothing"
        )]
        crate::files::write(&path, "").expect("a new in-memory directory accepts a file");
        Self { path }
    }

    /// The file's path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Set when the entry at `path` last changed, below a [`MemoryDir`] or on
/// disk.
///
/// # Errors
///
/// Fails when nothing is at `path`.
pub fn set_modified(path: &Path, modified: SystemTime) -> std::io::Result<()> {
    match memory::mounted(path) {
        Some(tree) => tree.set_modified(path, modified),
        None => std::fs::File::open(path)?.set_modified(modified),
    }
}

impl Drop for MemoryDir {
    fn drop(&mut self) {
        memory::unmount(self.id);
    }
}

/// Writes `contents` to `path` and makes it executable (mode `0o755`), so a
/// test can then run it as a stand-in tool, hook or wrapper.
///
/// A child `/bin/sh` writes the file. This process never opens `path`, and
/// that is the point. Tests run on parallel threads, and any of them can fork
/// to spawn a process. A forked child gets a copy of every descriptor this
/// process holds and keeps it until it execs (`O_CLOEXEC` closes it only at
/// exec). On Linux, `execve` fails with `ETXTBSY` ("Text file busy") while
/// any process holds a write descriptor on the file's inode. So
/// `std::fs::write` followed by a spawn races any sibling fork that lands
/// while the file is open.
///
/// Writing to a temporary sibling and renaming it into place does not help:
/// rename keeps the inode, so the descriptor a racing child inherited is still
/// a write descriptor on the file that is then executed. Here the only write
/// descriptor lives in the child shell, which has exited (with every process
/// it started) before this function returns. No write descriptor on the inode
/// can exist when the caller execs it, whatever other threads do.
///
/// # Errors
///
/// Returns an error if the shell cannot be spawned or the write or `chmod`
/// fails.
#[cfg(unix)]
pub fn write_executable(path: &std::path::Path, contents: &str) -> std::io::Result<()> {
    let output = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            r#"printf '%s' "$1" > "$2" && chmod 755 "$2""#,
            "sh",
            contents,
        ])
        .arg(path)
        .output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "writing executable {} failed ({}): {}",
            path.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::write_executable;

    #[test]
    #[ignore = "integration: a real shell and file system"]
    fn writes_the_contents_verbatim() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tool");
        let contents = "#!/bin/sh\nprintf '%s\\n' \"$1\" 100% `x` -n\n";

        write_executable(&path, contents).unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
    }

    #[test]
    #[ignore = "integration: a real shell and file system"]
    fn makes_the_file_executable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tool");

        write_executable(&path, "#!/bin/sh\nexit 0\n").unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
    }

    #[test]
    #[ignore = "integration: a real shell and file system"]
    fn replaces_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tool");
        std::fs::write(&path, "a much longer original body").unwrap();

        write_executable(&path, "new").unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
    }

    #[test]
    #[ignore = "integration: a real shell and file system"]
    fn the_written_script_runs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tool with 'quotes'");

        write_executable(&path, "#!/bin/sh\necho \"ran with $1\"\nexit 3\n").unwrap();

        let output = std::process::Command::new(&path).arg("arg").output().unwrap();
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(String::from_utf8_lossy(&output.stdout), "ran with arg\n");
    }

    #[test]
    #[ignore = "integration: a real shell and file system"]
    fn a_missing_directory_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("absent/tool");

        let err = write_executable(&path, "#!/bin/sh\n").unwrap_err();

        assert!(err.to_string().contains("absent/tool"), "{err}");
    }
}
