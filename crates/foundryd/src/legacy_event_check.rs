//! Startup guard that refuses to launch foundryd when pre-0.17.0 event names
//! are still present on disk.
//!
//! The 0.17.0 cutover renamed several event types (see
//! `scripts/migrate-event-names.sh`). If the operator forgot to run the
//! migration, downstream consumers will silently miss these events. We fail
//! fast with a clear remediation message instead.

use std::io::{BufRead, BufReader};

/// Maximum bytes scanned per event file. The 0.17.0 legacy names predate any
/// large modern event file by years, so any occurrence sits near the start of
/// an old, small file. Capping the scan means an oversized event file — a
/// runaway has reached tens of GB in practice — can never hang or OOM startup
/// by being read in full (the original `read_to_string` wedged the daemon on a
/// 56 GB file).
const MAX_SCAN_BYTES_PER_FILE: u64 = 64 * 1024 * 1024;

/// Scan `~/.foundry/events/*.jsonl` for legacy event-type names that the
/// 0.17.0 cutover renames. Returns the first legacy name found, if any.
///
/// Reads each file line-by-line through a `BufReader` and stops after
/// [`MAX_SCAN_BYTES_PER_FILE`], so memory stays bounded regardless of file size.
pub fn detect_legacy_event_names(events_dir: &std::path::Path) -> Option<String> {
    const LEGACY: &[&str] = &[
        "maintenance_run_started",
        "maintenance_run_completed",
        "iteration_requested",
        "maintenance_requested",
        "greet_requested",
    ];

    // Missing dir = nothing to check. Any other error (permissions, etc.) is
    // unexpected and worth surfacing, since it silently skips the startup
    // guard this function exists to provide.
    let read_dir = match foundry_sdk::files::read_dir(events_dir) {
        Ok(read_dir) => read_dir,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            tracing::warn!(
                path = %events_dir.display(),
                error = %e,
                "unable to read events directory for legacy-event scan",
            );
            return None;
        }
    };

    for entry in read_dir.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(file) = foundry_sdk::files::open(&path) else {
            tracing::warn!(
                path = %path.display(),
                "unable to open event file for legacy-event scan; skipping",
            );
            continue;
        };
        let mut reader = BufReader::new(file);
        let mut scanned: u64 = 0;
        let mut line = String::new();
        loop {
            line.clear();
            let Ok(read) = reader.read_line(&mut line) else {
                tracing::warn!(
                    path = %path.display(),
                    "error reading event file during legacy-event scan; stopping scan of this file",
                );
                break;
            };
            if read == 0 {
                break; // EOF
            }
            scanned += read as u64;
            for name in LEGACY {
                // Cheap pre-filter then exact JSON match.
                if line.contains(name) && line.contains(&format!(r#""event_type":"{name}""#)) {
                    return Some((*name).to_string());
                }
            }
            if scanned >= MAX_SCAN_BYTES_PER_FILE {
                tracing::warn!(
                    path = %path.display(),
                    scanned_bytes = scanned,
                    "legacy-event scan capped; event file is unusually large",
                );
                break;
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_legacy_maintenance_run_started() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let p = dir.path().join("2026-05.jsonl");
        foundry_sdk::files::write(
            &p,
            concat!(r#"{"id":"evt_a","event_type":"maintenance_run_started","project":"system","occurred_at":"2026-05-01T00:00:00Z","recorded_at":"2026-05-01T00:00:00Z","throttle":"full","payload":{}}"#, "\n"),
        )
        .unwrap();

        let result = detect_legacy_event_names(dir.path());
        assert_eq!(result.as_deref(), Some("maintenance_run_started"));
    }

    #[test]
    fn returns_none_for_clean_directory() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let p = dir.path().join("2026-05.jsonl");
        foundry_sdk::files::write(
            &p,
            concat!(r#"{"id":"evt_a","event_type":"maintenance_cycle_started","project":"system","occurred_at":"2026-05-01T00:00:00Z","recorded_at":"2026-05-01T00:00:00Z","throttle":"full","payload":{}}"#, "\n"),
        )
        .unwrap();

        assert!(detect_legacy_event_names(dir.path()).is_none());
    }

    #[test]
    fn returns_none_for_missing_directory() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let missing = dir.path().join("does-not-exist");
        assert!(detect_legacy_event_names(&missing).is_none());
    }

    #[test]
    fn detect_legacy_event_names_returns_none_for_missing_dir() {
        // Unchanged behaviour: a missing directory is not a fault to warn
        // about — it's the common "no events written yet" case.
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let missing = dir.path().join("does-not-exist");
        assert!(detect_legacy_event_names(&missing).is_none());
    }

    #[test]
    fn an_events_path_that_cannot_be_listed_is_not_a_legacy_finding() {
        // Distinct from the missing-dir case (ErrorKind::NotFound): this fault
        // is warned about rather than treated as "nothing to check". It must
        // still return a sane value (None) rather than panicking.
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let not_a_directory = dir.path().join("events");
        foundry_sdk::files::write(&not_a_directory, "").unwrap();
        assert_eq!(detect_legacy_event_names(&not_a_directory), None);
    }
}
