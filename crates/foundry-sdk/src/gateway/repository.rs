use std::path::Path;

use anyhow::Result;

use super::CommandResult;

/// Runs one short command in a directory and waits for it: the working
/// directory, the program and its arguments.
///
/// This is the synchronous counterpart of [`ShellGateway`](super::ShellGateway),
/// for code that reads a repository while it holds a store or ledger lock and so
/// cannot await. Production passes [`run_repository_command`]; a test passes
/// `MemoryGit::run_command`. Async callers must use `spawn_blocking`.
pub type RepositoryCommands = dyn Fn(&Path, &str, &[&str]) -> Result<CommandResult> + Send + Sync;

/// Run a real command and wait for it.
///
/// # Errors
///
/// Fails when the command cannot be started, or when its standard output is not
/// UTF-8: replacing those bytes could make two different outputs compare equal.
pub fn run_repository_command(
    directory: &Path,
    program: &str,
    args: &[&str],
) -> Result<CommandResult> {
    let output = std::process::Command::new(program).args(args).current_dir(directory).output()?;
    Ok(CommandResult {
        stdout: String::from_utf8(output.stdout)?,
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        exit_code: output.status.code().unwrap_or(-1),
        success: output.status.success(),
    })
}
