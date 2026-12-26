//! Where a run's own files go: scratch, sandbox policies and gate logs, and how
//! much free disk space the run needs.
//!
//! In production this is the Foundry home and the system temporary directory.
//! Test builds (`cfg(test)` or the `test-support` feature) use one in-memory
//! home instead, so a suite that drives agents or failing gates never writes
//! into a real Foundry home, and needs none to exist or its disk to have room.

use std::path::PathBuf;

#[cfg(any(test, feature = "test-support"))]
fn in_memory_home() -> PathBuf {
    static HOME: std::sync::LazyLock<PathBuf> =
        std::sync::LazyLock::new(|| foundry_sdk::test_support::MemoryDir::new().keep());
    HOME.clone()
}

/// The Foundry home for a run's private files.
pub(crate) fn home() -> PathBuf {
    #[cfg(any(test, feature = "test-support"))]
    return in_memory_home();
    #[cfg(not(any(test, feature = "test-support")))]
    return foundry_sdk::paths::foundry_home();
}

/// The evidence store runs write their scratch directories into.
pub(crate) fn evidence_dir() -> PathBuf {
    #[cfg(any(test, feature = "test-support"))]
    return in_memory_home().join("evidence");
    #[cfg(not(any(test, feature = "test-support")))]
    return foundry_sdk::paths::evidence_dir();
}

/// The root task worktrees are created under. Real Git cannot see the
/// in-memory one, so an integration test gives its blocks a real root.
pub(crate) fn worktrees_dir() -> PathBuf {
    #[cfg(any(test, feature = "test-support"))]
    return in_memory_home().join("worktrees");
    #[cfg(not(any(test, feature = "test-support")))]
    return foundry_sdk::paths::worktrees_dir();
}

/// The root preservation bundles are written under when a push fails.
pub(crate) fn preserved_dir() -> PathBuf {
    #[cfg(any(test, feature = "test-support"))]
    return in_memory_home().join("preserved");
    #[cfg(not(any(test, feature = "test-support")))]
    return foundry_sdk::paths::preserved_dir();
}

/// The free space a filesystem needs before work starts on it.
///
/// Off in test builds: how full the host's disk is must not decide a test.
/// Tests of the check itself pass their own threshold.
pub(crate) fn disk_threshold() -> foundry_sdk::disk::DiskThreshold {
    #[cfg(any(test, feature = "test-support"))]
    return foundry_sdk::disk::DiskThreshold {
        min_free_bytes: 0,
        min_free_percent: 0,
    };
    #[cfg(not(any(test, feature = "test-support")))]
    return foundry_sdk::disk::DiskThreshold::from_env();
}

/// The parent of a short-lived directory nothing keeps.
pub(crate) fn temporary() -> PathBuf {
    #[cfg(any(test, feature = "test-support"))]
    return in_memory_home().join("tmp");
    #[cfg(not(any(test, feature = "test-support")))]
    return std::env::temp_dir();
}
