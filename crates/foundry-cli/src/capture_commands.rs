//! Run a command without copying its verbose output into an agent conversation.
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result};

/// How much of each log a failure report shows.
const TAIL_BYTES: u64 = 2048;

/// The last [`TAIL_BYTES`] of the log at `path`.
fn tail(path: &Path) -> Result<String> {
    let mut file = foundry_sdk::files::open(path)?;
    let len = file.seek(SeekFrom::End(0))?;
    file.seek(SeekFrom::Start(len.saturating_sub(TAIL_BYTES)))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Where logs go: `--log-dir`, else the agent session's scratch directory
/// (`$FOUNDRY_SCRATCH_DIR/logs`) when Foundry set one, else `tool-logs` in the
/// Foundry home. An empty scratch value counts as unset.
fn log_directory(
    log_dir: Option<PathBuf>,
    scratch: Option<std::ffi::OsString>,
    foundry_home: &Path,
) -> PathBuf {
    log_dir.unwrap_or_else(|| match scratch {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir).join("logs"),
        _ => foundry_home.join("tool-logs"),
    })
}

/// The exit code a shell caller sees for a child that ended with `status`: its
/// own, or 1 when a signal ended it.
fn exit_code(status: Option<i32>) -> i32 {
    status.unwrap_or(1)
}

/// What the operator sees of a command that ended with `code`: where its full
/// logs are and, when it failed, the end of each.
fn report(program: &str, code: i32, stdout: &Path, stderr: &Path) -> Result<String> {
    let failures = if code == 0 {
        String::new()
    } else {
        format!("{}\n{}", tail(stdout)?, tail(stderr)?)
    };
    Ok(crate::render::capture::result(program, code, stdout, stderr, &failures))
}

/// Preserve both streams and return the child's exit code, including failures.
pub async fn capture(log_dir: Option<PathBuf>, command: Vec<String>) -> Result<i32> {
    let directory = log_directory(
        log_dir,
        std::env::var_os(foundry_sdk::paths::SCRATCH_DIR_ENV),
        &foundry_sdk::paths::foundry_home(),
    );
    std::fs::create_dir_all(&directory)?;
    let id = format!(
        "{}-{}",
        std::process::id(),
        foundry_sdk::time::UtcDateTime::now()
            .timestamp_nanos_opt()
            .context("clock out of range")?
    );
    let stdout = directory.join(format!("{id}.stdout.log"));
    let stderr = directory.join(format!("{id}.stderr.log"));
    let program = command.first().context("capture requires a command after --")?;
    let status = tokio::process::Command::new(program)
        .args(&command[1..])
        .stdin(Stdio::inherit())
        .stdout(std::fs::OpenOptions::new().write(true).create_new(true).open(&stdout)?)
        .stderr(std::fs::OpenOptions::new().write(true).create_new(true).open(&stderr)?)
        .kill_on_drop(true)
        .status()
        .await
        .with_context(|| format!("run {program}"))?;
    let code = exit_code(status.code());
    print!("{}", report(program, code, &stdout, &stderr)?);
    Ok(code)
}

/// CLI boundary: preserve the child's exit status for shell callers.
pub async fn run(log_dir: Option<PathBuf>, command: Vec<String>) -> Result<()> {
    let code = capture(log_dir, command).await?;
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use foundry_sdk::test_support::MemoryDir;

    use super::*;

    #[test]
    fn logs_go_to_the_named_then_the_scratch_then_the_home_directory() {
        let home = Path::new("/home/foundry");
        let choose = |log_dir: Option<&str>, scratch: Option<&str>| {
            log_directory(log_dir.map(PathBuf::from), scratch.map(Into::into), home)
        };
        assert_eq!(choose(Some("/logs"), Some("/scratch")), Path::new("/logs"));
        assert_eq!(choose(None, Some("/scratch")), Path::new("/scratch/logs"));
        assert_eq!(choose(None, None), home.join("tool-logs"));
        assert_eq!(choose(None, Some("")), home.join("tool-logs"));
    }

    #[test]
    fn a_child_ended_by_a_signal_is_a_failure() {
        assert_eq!(exit_code(Some(0)), 0);
        assert_eq!(exit_code(Some(7)), 7);
        assert_eq!(exit_code(None), 1);
    }

    #[test]
    fn a_failure_report_is_bounded_and_ends_with_the_failure() {
        let dir = MemoryDir::new();
        let (stdout, stderr) = (dir.path().join("a.stdout.log"), dir.path().join("a.stderr.log"));
        foundry_sdk::files::write(&stdout, "verbose-build-line\n".repeat(4000)).unwrap();
        foundry_sdk::files::write(&stderr, "actual-failure\n").unwrap();

        let failed = report("sh", 7, &stdout, &stderr).unwrap();
        assert!(failed.len() < 5000);
        assert!(failed.contains("actual-failure"));
        assert!(failed.contains(&stdout.display().to_string()), "{failed}");

        let passed = report("sh", 0, &stdout, &stderr).unwrap();
        assert!(!passed.contains("verbose-build-line"), "{passed}");
        assert!(!passed.contains("actual-failure"), "{passed}");
    }
}
