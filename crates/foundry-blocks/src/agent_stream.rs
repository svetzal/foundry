//! Streaming runner for agent invocations whose stdout must be captured
//! line-by-line and tee'd to a session log file as the process runs.

use std::path::Path;
use std::pin::Pin;
use std::process::ExitStatus;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::task::JoinHandle;

/// A single line produced by an agent's streaming stdout, after writing to disk.
#[derive(Debug, Clone)]
pub struct StreamedLine {
    pub raw: String,
}

/// Outcome of a streaming agent run.
#[derive(Debug, Clone)]
pub struct AgentStreamOutcome {
    pub exit_code: i32,
    pub success: bool,
    pub stderr: String,
    pub bytes_written: u64,
    /// Lines collected during the run (parsed by the caller).
    pub lines: Vec<StreamedLine>,
}

/// One streaming agent run: the child to spawn, what to feed it, and where to
/// tee its stdout.
///
/// A struct rather than a parameter list because the run now carries an
/// optional stdin payload as well — see [`StreamRun::stdin`].
#[derive(Clone, Copy)]
pub struct StreamRun<'a> {
    pub working_dir: &'a Path,
    pub command: &'a str,
    pub args: &'a [&'a str],
    pub env: Option<&'a [(String, String)]>,
    /// Bytes to write to the child's stdin, which is then closed.
    ///
    /// `None` leaves stdin closed outright (`Stdio::null()`). That is the
    /// default because some agentic CLIs block forever after bootstrap on an
    /// inherited stdin that never closes.
    ///
    /// Supply `Some(..)` to hand the child a payload too large for a single
    /// argv element: Linux caps one argument at `MAX_ARG_STRLEN` (131072
    /// bytes), and exceeding it fails the spawn with `E2BIG`.
    pub stdin: Option<&'a [u8]>,
    /// Maximum runtime. `None` waits for completion without a clock deadline.
    pub timeout: Option<Duration>,
    pub log_path: &'a Path,
}

pub trait AgentStreamRunner: Send + Sync {
    /// Spawn `run.command` with `run.args` in `run.working_dir`, read stdout
    /// line by line, append every line (with trailing `\n`) to `run.log_path`,
    /// and return the collected lines + exit info.
    fn run<'a>(
        &'a self,
        run: StreamRun<'a>,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<AgentStreamOutcome>> + Send + 'a>>;
}

/// Production implementation: spawns a child process, reads stdout via
/// `tokio::io::BufReader::lines`, and tees each line to the supplied file.
pub struct ProcessAgentStreamRunner;

/// Write `payload` to the child's stdin on its own task, then close the pipe.
///
/// Its own task because a payload larger than the pipe buffer (64KB on Linux)
/// blocks until the child drains it, so writing inline would stall before
/// stdout is being read.
///
/// The write is best-effort: a child that exits before draining the prompt
/// breaks the pipe (`EPIPE`), and that is the child’s exit, not a runner
/// fault. Failing the run here would hide the real outcome behind
/// "failed to write prompt to child stdin" — no exit code, no stderr, no
/// interpretation. The caller’s `child.wait()` and drained stderr report the
/// outcome as they do for any other exit.
fn spawn_stdin_writer(
    mut pipe: impl AsyncWrite + Send + Unpin + 'static,
    payload: Vec<u8>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let write = async {
            pipe.write_all(&payload).await?;
            pipe.shutdown().await
        };
        if let Err(e) = write.await {
            // Best-effort: see this function’s docs — the child’s own exit code
            // and stderr are the outcome worth reporting, not this `EPIPE`.
            tracing::warn!(
                error = %e,
                "failed to write prompt to child stdin; reporting the child’s own exit instead"
            );
        }
        // Drop closes the pipe, so the child sees EOF.
        drop(pipe);
    })
}

/// What a spawned run leaves its reader to follow.
struct Streams<O, E, L> {
    stdout: O,
    stderr: E,
    /// Receives every stdout line.
    log: L,
    /// The task feeding the prompt to stdin, when there is one.
    stdin: Option<JoinHandle<()>>,
}

/// Collect a running child's output until `exit` resolves, teeing stdout to the
/// log line by line. `timeout` bounds the whole run.
async fn follow<O, E, L>(
    streams: Streams<O, E, L>,
    exit: impl Future<Output = std::io::Result<ExitStatus>>,
    timeout: Option<Duration>,
) -> Result<AgentStreamOutcome>
where
    O: AsyncRead + Unpin,
    E: AsyncRead + Send + Unpin + 'static,
    L: AsyncWrite + Unpin,
{
    let Streams {
        stdout,
        mut stderr,
        log,
        stdin,
    } = streams;

    // Drain stderr on its OWN task. If stdout and stderr are merely
    // `tokio::join!`-ed on one task, a disk write on the stdout path
    // suspends the task and stops draining stderr until it resumes — so
    // a child that bursts to one pipe while the parent is busy on the
    // other can fill a 64KB pipe buffer and block mid-run. Independent
    // tasks drain both pipes continuously.
    let stderr_handle = tokio::spawn(async move {
        let mut buf = String::new();
        stderr.read_to_string(&mut buf).await?;
        Ok::<String, anyhow::Error>(buf)
    });

    let combined = async {
        let mut reader = BufReader::new(stdout).lines();
        let mut lines: Vec<StreamedLine> = Vec::new();
        let mut bytes_written: u64 = 0;
        // Buffer the log writes. Flushing to disk on every single line
        // throttled how fast we drained the agent's stdout pipe; the pipe
        // filled during output bursts and the agent blocked on the write,
        // hanging the whole run. BufWriter batches syscalls so the pipe is
        // drained promptly; we flush once at the end.
        let mut log_writer = tokio::io::BufWriter::new(log);
        while let Some(line) = reader.next_line().await? {
            let with_newline = format!("{line}\n");
            log_writer.write_all(with_newline.as_bytes()).await?;
            bytes_written = bytes_written.saturating_add(with_newline.len() as u64);
            lines.push(StreamedLine { raw: line });
        }
        log_writer.flush().await?;
        if let Some(handle) = stdin {
            handle.await.context("stdin writer task failed to join")?;
        }
        let exit = exit.await?;
        Ok::<_, anyhow::Error>(AgentStreamOutcome {
            exit_code: exit.code().unwrap_or(-1),
            success: exit.success(),
            stderr: stderr_handle.await??,
            bytes_written,
            lines,
        })
    };

    match timeout {
        Some(timeout) => tokio::time::timeout(timeout, combined).await.with_context(|| {
            format!("agent stream timed out after {:.1}s", timeout.as_secs_f64())
        })?,
        None => combined.await,
    }
}

/// The error for an agent the OS would not start.
///
/// It carries the OS error text in the message itself. A prompt that exceeds
/// `MAX_ARG_STRLEN` fails here with `Argument list too long (os error 7)`, and
/// without the cause the record reads as an unexplained "failed to spawn
/// claude".
fn spawn_failed(command: &str, error: &std::io::Error) -> anyhow::Error {
    anyhow::anyhow!("failed to spawn {command}: {error}")
}

impl AgentStreamRunner for ProcessAgentStreamRunner {
    fn run<'a>(
        &'a self,
        run: StreamRun<'a>,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<AgentStreamOutcome>> + Send + 'a>> {
        Box::pin(async move {
            let StreamRun {
                working_dir,
                command,
                args,
                env,
                stdin,
                timeout,
                log_path,
            } = run;

            if let Some(parent) = log_path.parent() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .with_context(|| format!("failed to create log dir {}", parent.display()))?;
            }

            let log = tokio::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(log_path)
                .await
                .with_context(|| format!("failed to open log file {}", log_path.display()))?;

            // Stdin stays closed unless there is a payload to pipe in. The
            // writer closes the pipe afterwards, so the child sees a normal EOF.
            let mut cmd = crate::shell::child_command(working_dir, command, args, env);
            if stdin.is_some() {
                cmd.stdin(std::process::Stdio::piped());
            }
            let mut child = cmd.spawn().map_err(|error| spawn_failed(command, &error))?;

            let stdout = child.stdout.take().context("missing stdout pipe")?;
            let stderr = child.stderr.take().context("missing stderr pipe")?;
            let stdin = match stdin {
                Some(bytes) => Some(spawn_stdin_writer(
                    child.stdin.take().context("missing stdin pipe")?,
                    bytes.to_vec(),
                )),
                None => None,
            };

            let streams = Streams {
                stdout,
                stderr,
                log,
                stdin,
            };
            follow(streams, child.wait(), timeout).await
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt as _;

    /// Larger than Linux's `MAX_ARG_STRLEN` (131072 bytes), so it cannot ride
    /// in a single argv element, and larger than any pipe buffer.
    const LARGE_PROMPT: usize = 131_072 + 4096;

    /// Waiting for a child that has exited with `code`.
    fn exited(code: i32) -> std::future::Ready<std::io::Result<ExitStatus>> {
        std::future::ready(Ok(ExitStatus::from_raw(code << 8)))
    }

    /// Follow a child that has printed `stdout` and `stderr` and exited `code`.
    /// Returns the outcome and what reached the log.
    async fn follow_finished(
        stdout: &[u8],
        stderr: &'static [u8],
        code: i32,
    ) -> (AgentStreamOutcome, String) {
        let mut log = Vec::new();
        let streams = Streams {
            stdout,
            stderr,
            log: &mut log,
            stdin: None,
        };
        let outcome = follow(streams, exited(code), None).await.unwrap();
        (outcome, String::from_utf8(log).unwrap())
    }

    fn raw_lines(outcome: &AgentStreamOutcome) -> Vec<&str> {
        outcome.lines.iter().map(|line| line.raw.as_str()).collect()
    }

    #[tokio::test]
    async fn stdout_lines_are_collected_and_teed_to_the_log() {
        let (outcome, log) = follow_finished(b"line one\nline two\nline three\n", b"", 0).await;

        assert!(outcome.success);
        assert_eq!(outcome.exit_code, 0);
        assert_eq!(raw_lines(&outcome), ["line one", "line two", "line three"]);
        assert_eq!(log, "line one\nline two\nline three\n");
        assert_eq!(outcome.bytes_written, log.len() as u64);
    }

    #[tokio::test]
    async fn a_last_line_without_a_newline_is_kept_and_terminated_in_the_log() {
        let (outcome, log) = follow_finished(b"one\ntwo", b"", 0).await;

        assert_eq!(raw_lines(&outcome), ["one", "two"]);
        assert_eq!(log, "one\ntwo\n");
    }

    #[tokio::test]
    async fn a_failed_child_reports_its_exit_code_and_stderr() {
        let (outcome, _) = follow_finished(b"", b"boom\n", 17).await;

        assert!(!outcome.success);
        assert_eq!(outcome.exit_code, 17);
        assert_eq!(outcome.stderr, "boom\n");
    }

    /// The child drains stdin through a pipe far smaller than the prompt while
    /// its output is being followed, so the prompt must be fed concurrently.
    #[tokio::test]
    async fn a_prompt_larger_than_the_pipe_reaches_the_child_intact() {
        let (pipe, mut child_stdin) = tokio::io::duplex(64);
        let (mut child_stdout, stdout) = tokio::io::duplex(64);
        let child = async move {
            let mut received = Vec::new();
            child_stdin.read_to_end(&mut received).await?;
            let intact = received.iter().all(|byte| *byte == b'x');
            child_stdout
                .write_all(format!("{} {intact}\n", received.len()).as_bytes())
                .await
        };
        let streams = Streams {
            stdout,
            stderr: tokio::io::empty(),
            log: tokio::io::sink(),
            stdin: Some(spawn_stdin_writer(pipe, vec![b'x'; LARGE_PROMPT])),
        };

        let (outcome, child) = tokio::join!(follow(streams, exited(0), None), child);

        child.unwrap();
        assert_eq!(raw_lines(&outcome.unwrap()), [format!("{LARGE_PROMPT} true")]);
    }

    /// A child that exits without reading its prompt breaks the stdin pipe.
    /// That `EPIPE` must not become the run's error: the child's own exit code
    /// and stderr are the outcome worth reporting.
    #[tokio::test]
    async fn a_child_that_dies_before_draining_stdin_still_reports_its_own_exit() {
        let (pipe, child_stdin) = tokio::io::duplex(64);
        drop(child_stdin);
        let streams = Streams {
            stdout: tokio::io::empty(),
            stderr: &b"boom"[..],
            log: tokio::io::sink(),
            stdin: Some(spawn_stdin_writer(pipe, vec![b'x'; LARGE_PROMPT])),
        };

        let outcome = follow(streams, exited(17), None).await.unwrap();

        assert_eq!(outcome.exit_code, 17);
        assert_eq!(outcome.stderr, "boom");
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_past_its_limit_is_a_timeout_error() {
        let (_child_stdout, stdout) = tokio::io::duplex(64);
        let streams = Streams {
            stdout,
            stderr: tokio::io::empty(),
            log: tokio::io::sink(),
            stdin: None,
        };

        let err = follow(streams, std::future::pending(), Some(Duration::from_secs(90)))
            .await
            .unwrap_err();

        assert_eq!(err.to_string(), "agent stream timed out after 90.0s");
    }

    #[test]
    fn a_spawn_failure_message_carries_the_os_error() {
        let err = spawn_failed("claude", &std::io::Error::from_raw_os_error(7));

        let text = err.to_string();
        assert!(text.starts_with("failed to spawn claude: "), "{text}");
        assert!(text.contains("os error 7"), "{text}");
    }

    // --- real processes -----------------------------------------------------

    /// Run `sh -c script` for real; returns the outcome and the log it wrote.
    async fn run_sh(script: &str, stdin: Option<&[u8]>) -> (AgentStreamOutcome, String) {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("sessions/run.jsonl");
        let outcome = ProcessAgentStreamRunner
            .run(StreamRun {
                working_dir: dir.path(),
                command: "sh",
                args: &["-c", script],
                env: None,
                stdin,
                timeout: None,
                log_path: &log,
            })
            .await
            .unwrap();
        (outcome, std::fs::read_to_string(&log).unwrap())
    }

    #[tokio::test]
    #[ignore = "integration: spawns processes"]
    async fn a_real_child_reads_a_large_prompt_from_stdin_and_its_output_is_logged() {
        let (outcome, log) = run_sh("wc -c", Some(&vec![b'x'; LARGE_PROMPT])).await;

        assert!(outcome.success, "{outcome:?}");
        assert_eq!(outcome.lines[0].raw.trim(), LARGE_PROMPT.to_string());
        assert_eq!(log.trim(), LARGE_PROMPT.to_string());
    }

    #[tokio::test]
    #[ignore = "integration: spawns processes"]
    async fn a_real_child_without_a_prompt_finds_stdin_closed() {
        let (outcome, _) = run_sh("wc -c", None).await;

        assert_eq!(outcome.lines[0].raw.trim(), "0");
    }

    #[tokio::test]
    #[ignore = "integration: spawns processes"]
    async fn a_real_child_that_breaks_the_stdin_pipe_reports_its_own_exit() {
        let (outcome, _) = run_sh("echo boom >&2; exit 17", Some(&vec![b'x'; LARGE_PROMPT])).await;

        assert_eq!(outcome.exit_code, 17);
        assert_eq!(outcome.stderr, "boom\n");
    }
}
