// This module provides a public async shell-runner API consumed by block
// implementations.  Dead-code warnings are suppressed here because callers are
// added incrementally in subsequent tasks.
#![allow(dead_code)]

use std::path::Path;
use std::process::Output;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::process::Command;

/// The default command timeout: 5 minutes.
pub(crate) const DEFAULT_TIMEOUT: Duration = Duration::from_secs(300);

// `CommandResult` is part of the SDK gateway contract. Re-exported here so the
// existing `crate::shell::CommandResult` paths keep resolving.
pub use foundry_sdk::gateway::CommandResult;

/// Run an external command asynchronously.
///
/// # Arguments
///
/// * `working_dir` — directory in which the command is executed.
/// * `command` — program name or path.
/// * `args` — arguments passed to the program.
/// * `env` — optional list of `(key, value)` environment-variable overrides
///   that are *added to* (not replacing) the inherited environment.
/// * `timeout` — optional maximum wall-clock time allowed; defaults to 5 minutes.
///
/// # Errors
///
/// Returns an error when the timeout elapses before the command completes, or
/// when the OS fails to spawn/wait on the child process.
pub async fn run(
    working_dir: &Path,
    command: &str,
    args: &[&str],
    env: Option<&[(String, String)]>,
    timeout: Option<Duration>,
) -> Result<CommandResult> {
    let timeout = timeout.unwrap_or(DEFAULT_TIMEOUT);

    tracing::info!(
        command,
        args = ?args,
        working_dir = %working_dir.display(),
        "running shell command",
    );

    let child = child_command(working_dir, command, args, env)
        .spawn()
        .map_err(|error| spawn_failed(command, error))?;
    finish(command, timeout, child.wait_with_output()).await
}

/// The child process to spawn: non-interactive, killed when its handle drops
/// (for example at a timeout), and carrying the active block's span context as
/// a W3C `TRACEPARENT` variable. With no span context in scope, an inherited
/// `TRACEPARENT` is removed. `env` is applied last, so the caller wins.
pub(crate) fn child_command(
    working_dir: &Path,
    command: &str,
    args: &[&str],
    env: Option<&[(String, String)]>,
) -> Command {
    let mut cmd = Command::new(command);
    cmd.current_dir(working_dir)
        .args(args)
        // Close stdin. These are non-interactive subprocesses; some commands
        // block forever on an inherited open stdin that never closes.
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    foundry_sdk::span_context::inject_traceparent(&mut cmd);
    if let Some(pairs) = env {
        cmd.envs(pairs.iter().map(|(key, value)| (key, value)));
    }
    cmd
}

/// The error for a command the OS would not start.
pub(crate) fn spawn_failed(command: &str, error: std::io::Error) -> anyhow::Error {
    anyhow::Error::new(error).context(format!("failed to spawn command: {command}"))
}

/// Wait at most `timeout` for a spawned command's output and interpret it.
/// Dropping `output` at the timeout is what kills the child.
pub(crate) async fn finish(
    command: &str,
    timeout: Duration,
    output: impl Future<Output = std::io::Result<Output>>,
) -> Result<CommandResult> {
    let output = tokio::time::timeout(timeout, output)
        .await
        .with_context(|| {
            format!("command timed out after {:.1}s: {command}", timeout.as_secs_f64())
        })?
        .with_context(|| format!("failed to wait on command: {command}"))?;

    let result = CommandResult {
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        // A child killed by a signal has no exit code.
        exit_code: output.status.code().unwrap_or(-1),
        success: output.status.success(),
    };

    tracing::info!(
        command,
        exit_code = result.exit_code,
        success = result.success,
        stdout_bytes = output.stdout.len(),
        stderr_bytes = output.stderr.len(),
        "shell command finished",
    );

    Ok(result)
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::process::ExitStatusExt as _;
    use std::process::ExitStatus;

    use foundry_sdk::span_context::{SPAN_CONTEXT, SpanContext};

    use super::*;

    /// What a child that exited with `code` leaves behind.
    fn output(code: i32, stdout: &[u8], stderr: &[u8]) -> Output {
        Output {
            status: ExitStatus::from_raw(code << 8),
            stdout: stdout.to_vec(),
            stderr: stderr.to_vec(),
        }
    }

    async fn finished(output: std::io::Result<Output>) -> Result<CommandResult> {
        finish("tool", DEFAULT_TIMEOUT, std::future::ready(output)).await
    }

    /// What `cmd` does to the inherited environment: each variable it sets, and
    /// `None` for each it removes.
    fn environment(cmd: &Command) -> Vec<(String, Option<String>)> {
        let text = |value: &std::ffi::OsStr| value.to_string_lossy().into_owned();
        cmd.as_std()
            .get_envs()
            .map(|(key, value)| (text(key), value.map(text)))
            .collect()
    }

    fn set(name: &str, value: &str) -> (String, Option<String>) {
        (name.to_string(), Some(value.to_string()))
    }

    fn span() -> SpanContext {
        SpanContext {
            trace_id: "0123456789abcdef0123456789abcdef".to_string(),
            span_id: "fedcba9876543210".to_string(),
        }
    }

    #[tokio::test]
    async fn a_zero_exit_succeeds_and_keeps_both_streams_apart() {
        let result = finished(Ok(output(0, b"out_msg\n", b"err_msg\n"))).await.unwrap();

        assert!(result.success);
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.stdout, "out_msg\n");
        assert_eq!(result.stderr, "err_msg\n");
    }

    #[tokio::test]
    async fn a_silent_command_yields_empty_strings() {
        let result = finished(Ok(output(0, b"", b""))).await.unwrap();

        assert_eq!((result.stdout.as_str(), result.stderr.as_str()), ("", ""));
    }

    #[tokio::test]
    async fn a_non_zero_exit_is_a_result_and_not_an_error() {
        let result = finished(Ok(output(3, b"", b"why"))).await.unwrap();

        assert!(!result.success);
        assert_eq!(result.exit_code, 3);
        assert_eq!(result.stderr, "why");
    }

    #[tokio::test]
    async fn a_child_killed_by_a_signal_reports_minus_one() {
        let killed = Output {
            status: ExitStatus::from_raw(9),
            stdout: vec![],
            stderr: vec![],
        };

        let result = finished(Ok(killed)).await.unwrap();

        assert!(!result.success);
        assert_eq!(result.exit_code, -1);
    }

    #[tokio::test]
    async fn output_that_is_not_utf8_is_kept_with_replacement_characters() {
        let result = finished(Ok(output(0, b"ok \xff", b""))).await.unwrap();

        assert_eq!(result.stdout, "ok \u{fffd}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_command_still_running_at_its_limit_is_a_timeout_error() {
        let started = tokio::time::Instant::now();

        let err = finish("sleep", Duration::from_millis(1500), std::future::pending())
            .await
            .unwrap_err();

        assert_eq!(started.elapsed(), Duration::from_millis(1500));
        assert!(format!("{err:#}").starts_with("command timed out after 1.5s: sleep"), "{err:#}");
    }

    #[tokio::test]
    async fn a_failed_wait_names_the_command_and_the_cause() {
        let err = finished(Err(std::io::Error::other("no child"))).await.unwrap_err();

        assert_eq!(format!("{err:#}"), "failed to wait on command: tool: no child");
    }

    #[test]
    fn a_failed_spawn_names_the_command_and_the_cause() {
        let err = spawn_failed("tool", std::io::Error::from_raw_os_error(2));

        let message = format!("{err:#}");
        assert!(message.starts_with("failed to spawn command: tool: "), "{message}");
        assert!(message.contains("os error 2"), "{message}");
    }

    #[test]
    fn the_child_gets_the_directory_the_arguments_and_the_callers_environment() {
        let env = [("FOUNDRY_TEST_VAR".to_string(), "hello_env".to_string())];

        let cmd = child_command(Path::new("/work"), "tool", &["--json", "a b"], Some(&env));

        assert_eq!(cmd.as_std().get_program(), "tool");
        assert_eq!(cmd.as_std().get_args().collect::<Vec<_>>(), ["--json", "a b"]);
        assert_eq!(cmd.as_std().get_current_dir(), Some(Path::new("/work")));
        assert!(environment(&cmd).contains(&set("FOUNDRY_TEST_VAR", "hello_env")));
        assert!(cmd.get_kill_on_drop());
    }

    #[tokio::test]
    async fn the_child_carries_the_active_span_as_traceparent() {
        let expected = span().traceparent();

        let cmd = SPAN_CONTEXT
            .scope(span(), async { child_command(Path::new("/work"), "tool", &[], None) })
            .await;

        assert_eq!(environment(&cmd), [set("TRACEPARENT", &expected)]);
    }

    #[tokio::test]
    async fn a_traceparent_the_caller_sets_wins_over_the_active_span() {
        let env = [("TRACEPARENT".to_string(), "caller".to_string())];

        let cmd = SPAN_CONTEXT
            .scope(span(), async { child_command(Path::new("/work"), "tool", &[], Some(&env)) })
            .await;

        assert_eq!(environment(&cmd), [set("TRACEPARENT", "caller")]);
    }

    #[test]
    fn without_an_active_span_an_inherited_traceparent_is_removed() {
        let cmd = child_command(Path::new("/work"), "tool", &[], None);

        assert_eq!(environment(&cmd), [("TRACEPARENT".to_string(), None)]);
    }

    // --- real processes -----------------------------------------------------

    #[tokio::test]
    #[ignore = "integration: spawns processes"]
    async fn a_real_child_gets_its_environment_and_a_closed_stdin_and_reports_back() {
        let env = vec![("FOUNDRY_TEST_VAR".to_string(), "hello_env".to_string())];
        let script = "echo $FOUNDRY_TEST_VAR; wc -c; echo err_msg >&2; exit 3";

        let result = run(Path::new("/"), "sh", &["-c", script], Some(&env), None).await.unwrap();

        let words: Vec<&str> = result.stdout.split_whitespace().collect();
        assert_eq!(words, ["hello_env", "0"]);
        assert_eq!(result.stderr, "err_msg\n");
        assert_eq!(result.exit_code, 3);
        assert!(!result.success);
    }

    #[tokio::test]
    #[ignore = "integration: spawns processes"]
    async fn a_real_child_is_abandoned_at_its_limit() {
        let err = run(Path::new("/"), "sleep", &["60"], None, Some(Duration::from_millis(50)))
            .await
            .unwrap_err();

        assert!(format!("{err:#}").contains("timed out"), "{err:#}");
    }

    #[tokio::test]
    #[ignore = "integration: spawns processes"]
    async fn a_command_that_does_not_exist_fails_to_spawn() {
        let err = run(Path::new("/"), "this_command_does_not_exist_foundry", &[], None, None)
            .await
            .unwrap_err();

        assert!(format!("{err:#}").contains("failed to spawn"), "{err:#}");
    }
}
