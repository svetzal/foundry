//! Task workspace mechanics: where a task's worktree and branch live, and how
//! its work is committed, preserved, or thrown away.
//!
//! These were private to `blocks::finalize_task` and `blocks::task_workspace`
//! until cancellation needed them too. `FinalizeTask` disposes of a workspace
//! at the *end* of a healthy task; `DisposeCampaignWork` disposes of one that
//! was orphaned when an operator killed the run mid-flight. Both need the same
//! primitives, and — more importantly — both need to agree on exactly which
//! path and branch a workspace id names.
//!
//! [`task_workspace_paths`] is that single agreement. Deriving the path in one
//! place and the branch in another is how disposal silently starts missing
//! worktrees, so every caller goes through here.
//!
//! Landing policy (what may reach trunk, and how) deliberately stays in
//! `blocks::finalize_task` — that is judgement about work, not mechanics of
//! where it sits.

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

use crate::gateway::ShellGateway;
use crate::git_hook_timeout::{GitCommandTimedOut, GitHookTimeout, is_shell_timeout};

/// Reduce a project or campaign name to something safe in a path and a git ref.
pub(crate) fn slug(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

/// The worktree path and branch name a `(project, workspace_id)` pair denotes.
///
/// The single source of truth for this derivation. `prepare_task_workspace`
/// creates what this returns; `DisposeCampaignWork` finds what this returns.
/// If the two ever computed it separately they would drift, and disposal would
/// quietly leave orphaned worktrees on disk.
///
/// The worktrees root is always the caller's: a block holds the one it was
/// built with, so a test can give it a root of its own.
pub(crate) fn task_workspace_paths(
    worktrees_root: &Path,
    project_name: &str,
    workspace_id: &str,
) -> (PathBuf, String) {
    let project = slug(project_name);
    let path = worktrees_root.join(&project).join(workspace_id);
    let branch = format!("foundry-task/{project}-{workspace_id}");
    (path, branch)
}

/// How many run-id characters disambiguate a re-dispatched cycle.
const RUN_FRAGMENT_LEN: usize = 6;

/// The workspace id for one campaign cycle: `{campaign}-c{cycle}-{run fragment}`.
///
/// The run fragment keeps a re-dispatched cycle from colliding with the
/// worktree its earlier attempt left behind, which `prepare_task_workspace`
/// would otherwise refuse outright.
pub(crate) fn campaign_workspace_id(campaign: &str, cycle: u64, run_id: &str) -> String {
    let fragment: String =
        run_id.trim_start_matches("evt_").chars().take(RUN_FRAGMENT_LEN).collect();
    format!("{}-c{cycle}-{fragment}", slug(campaign))
}

/// Whether `workspace_id` is a cycle of `campaign`.
///
/// Cancellation knows the campaign but not which cycle was in flight, nor the
/// run fragment, so disposal has to recognise the campaign's worktrees on
/// disk. It parses rather than prefix-matches deliberately: campaign `ship`
/// and campaign `ship-c2` produce ids sharing the prefix `ship-c`, so a
/// `starts_with` would let one campaign's cancellation delete the other's
/// work. Requiring a numeric cycle and a dash-free fragment separates them —
/// `ship-c2-c1-999999` (campaign `ship-c2`, cycle 1) fails to parse as a cycle
/// of `ship` because `c1-999999` is not a run fragment.
pub(crate) fn is_campaign_workspace(campaign: &str, workspace_id: &str) -> bool {
    let Some(rest) = workspace_id.strip_prefix(&format!("{}-c", slug(campaign))) else {
        return false;
    };
    let Some((cycle, fragment)) = rest.split_once('-') else {
        return false;
    };
    !cycle.is_empty()
        && cycle.chars().all(|c| c.is_ascii_digit())
        && !fragment.is_empty()
        && fragment.chars().all(|c| c.is_ascii_alphanumeric())
}

/// The workspace id for a task that no campaign owns.
pub(crate) fn run_workspace_id(run_id: &str) -> String {
    run_id.trim_start_matches("evt_").chars().take(12).collect()
}

pub(crate) async fn run(
    shell: &dyn ShellGateway,
    cwd: &Path,
    args: &[&str],
) -> Result<crate::shell::CommandResult> {
    shell.run(cwd, "git", args, None, None).await
}

/// Most of a failed git command's stderr that an error message carries.
///
/// Git runs repository hooks inside the command, and a hook's output goes to
/// git's stderr. On 2026-10-25 a pre-push hook that ran a project's whole
/// validation made one failed `git push` write 420 KB of stderr. That text
/// became the task run's stored summary and was copied into the campaign's
/// formation prompt, which then exceeded its budget on every advance. Git
/// prints its own verdict last (`fatal: the remote end hung up unexpectedly`),
/// so the tail is kept. 4 KiB holds several dozen lines: far more than any
/// error git writes itself, and small enough to embed in an event or prompt.
pub(crate) const GIT_FAILURE_DETAIL_BYTES: usize = 4 * 1024;

/// The part of a failed git command's stderr that an error carries: its last
/// [`GIT_FAILURE_DETAIL_BYTES`], after a note saying how many bytes were
/// omitted when any were.
pub(crate) fn git_failure_detail(stderr: &str) -> String {
    crate::gate_runner::output::tail_bytes(stderr.trim(), GIT_FAILURE_DETAIL_BYTES)
}

pub(crate) async fn checked(shell: &dyn ShellGateway, cwd: &Path, args: &[&str]) -> Result<String> {
    let result = run(shell, cwd, args).await?;
    succeeded(args, &result)
}

/// Run a git command that can run repository hooks (`push`, `pull`, `merge`)
/// under `timeout` instead of the shell's general default.
///
/// Hooks are never bypassed, so the command is given the time the project's
/// validation needs. When it is still running at the limit, the error carries
/// a [`GitCommandTimedOut`] that names the command, the limit and how the
/// limit was derived; find it with `anyhow::Error::downcast_ref`.
pub(crate) async fn run_with_hook_timeout(
    shell: &dyn ShellGateway,
    cwd: &Path,
    args: &[&str],
    timeout: &GitHookTimeout,
) -> Result<crate::shell::CommandResult> {
    shell.run(cwd, "git", args, None, Some(timeout.limit)).await.map_err(|error| {
        if is_shell_timeout(&error) {
            error.context(GitCommandTimedOut {
                command: args.join(" "),
                timeout: *timeout,
            })
        } else {
            error
        }
    })
}

/// [`checked`] for a git command that can run repository hooks; see
/// [`run_with_hook_timeout`].
pub(crate) async fn checked_with_hook_timeout(
    shell: &dyn ShellGateway,
    cwd: &Path,
    args: &[&str],
    timeout: &GitHookTimeout,
) -> Result<String> {
    let result = run_with_hook_timeout(shell, cwd, args, timeout).await?;
    succeeded(args, &result)
}

/// The trimmed stdout of a git command that succeeded, or an error carrying
/// the bounded tail of its stderr.
fn succeeded(args: &[&str], result: &crate::shell::CommandResult) -> Result<String> {
    if !result.success {
        bail!(
            "git {} failed ({}): {}",
            args.join(" "),
            result.exit_code,
            git_failure_detail(&result.stderr)
        );
    }
    Ok(result.stdout.trim().to_string())
}

/// Run a git command whose outcome is cleanup, not correctness: log a failure
/// (spawn error or non-zero exit) rather than discarding it.
pub(crate) async fn run_best_effort(shell: &dyn ShellGateway, cwd: &Path, args: &[&str]) {
    match run(shell, cwd, args).await {
        Ok(result) if !result.success => {
            tracing::warn!(
                git_args = %args.join(" "),
                exit_code = result.exit_code,
                stderr = %git_failure_detail(&result.stderr),
                "best-effort cleanup command failed"
            );
        }
        Err(e) => {
            tracing::warn!(git_args = %args.join(" "), error = %e, "best-effort cleanup command failed to run");
        }
        Ok(_) => {}
    }
}

/// The directory in a project repository that no Foundry commit stages.
///
/// Foundry once told agents to write scratch (proof, logs, screenshots,
/// harness output) here, inside the checkout. Scratch now lives outside the
/// repository ([`crate::scratch`]), but a project can still have content here,
/// tracked or not. Every Foundry commit path stages through
/// [`stage_all_but_foundry_dir`], so nothing under it lands, whatever the
/// project's `.gitignore` says. The single exception is a deletion of a file
/// HEAD tracks there, so a project can clean up content it committed before.
pub(crate) const FOUNDRY_DIR: &str = ".foundry";

/// Run a git command that lists paths with `-z` and return them, empty
/// entries dropped. Not [`checked`]: trimming the output could alter a name.
async fn nul_separated_paths(
    shell: &dyn ShellGateway,
    worktree: &Path,
    args: &[&str],
) -> Result<Vec<String>> {
    let listing = run(shell, worktree, args).await?;
    if !listing.success {
        bail!(
            "git {} failed ({}): {}",
            args.join(" "),
            listing.exit_code,
            listing.stderr.trim()
        );
    }
    Ok(listing
        .stdout
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .collect())
}

/// Stage every change in `repo` except those under [`FOUNDRY_DIR`]. Under it,
/// only deletions of files HEAD tracks are staged: new files and
/// modifications never land, even when something else staged them.
pub(crate) async fn stage_all_but_foundry_dir(shell: &dyn ShellGateway, repo: &Path) -> Result<()> {
    // Stage everything, then return the index under .foundry to HEAD,
    // undoing whatever was staged there. No exclude pathspec: when
    // .gitignore ignores .foundry, git rejects a pathspec naming it ("paths
    // are ignored", exit 1), while `add -A .` skips ignored paths without
    // complaint.
    checked(shell, repo, &["add", "-A", "--", "."]).await?;
    checked(shell, repo, &["reset", "-q", "HEAD", "--", FOUNDRY_DIR]).await?;
    // With the index at HEAD, an index-to-worktree deletion is a file HEAD
    // tracks that was removed (or replaced with a directory).
    let deleted = nul_separated_paths(
        shell,
        repo,
        &[
            "diff",
            "--name-only",
            "-z",
            "--diff-filter=D",
            "--",
            FOUNDRY_DIR,
        ],
    )
    .await?;
    if !deleted.is_empty() {
        let mut args = vec!["--literal-pathspecs", "rm", "--cached", "--quiet", "--"];
        args.extend(deleted.iter().map(String::as_str));
        checked(shell, repo, &args).await?;
    }
    Ok(())
}

/// Whether the index holds staged changes. Errors when git cannot tell.
pub(crate) async fn has_staged_changes(shell: &dyn ShellGateway, repo: &Path) -> Result<bool> {
    let diff = run(shell, repo, &["diff", "--cached", "--quiet"]).await?;
    match diff.exit_code {
        0 => Ok(false),
        1 => Ok(true),
        code => anyhow::bail!("git staged diff failed ({code}): {}", diff.stderr),
    }
}

/// Commit whatever the agent left in the worktree, staged by
/// [`stage_all_but_foundry_dir`]. `Ok(false)` when the tree was already clean
/// or nothing committable remained.
pub(crate) async fn commit_worktree(
    shell: &dyn ShellGateway,
    worktree: &Path,
    project: &str,
) -> Result<bool> {
    let status = checked(shell, worktree, &["status", "--porcelain"]).await?;
    if status.is_empty() {
        return Ok(false);
    }
    stage_all_but_foundry_dir(shell, worktree).await?;
    if !has_staged_changes(shell, worktree).await? {
        return Ok(false);
    }
    checked(shell, worktree, &["commit", "-m", &format!("feat({project}): automated task")])
        .await?;
    Ok(true)
}

/// The files under [`FOUNDRY_DIR`] that did not land, as repository-relative
/// paths. [`clean_foundry_dir`] removes or restores exactly these.
#[derive(Debug, Default)]
pub(crate) struct UnlandedFoundryFiles {
    /// Untracked and ignored files, listed individually even inside
    /// untracked directories.
    pub(crate) untracked: Vec<String>,
    /// Files HEAD tracks whose working-tree content differs from HEAD.
    pub(crate) modified: Vec<String>,
}

/// List what [`commit_worktree`] kept out of the commit under
/// [`FOUNDRY_DIR`]. Call it after committing, so HEAD is the task commit.
///
/// A nested repository is listed by git as a directory (`path/`) and skipped,
/// because `git clean` without a second `-f` leaves it in place too.
pub(crate) async fn unlanded_foundry_files(
    shell: &dyn ShellGateway,
    worktree: &Path,
) -> Result<UnlandedFoundryFiles> {
    let untracked =
        nul_separated_paths(shell, worktree, &["ls-files", "--others", "-z", "--", FOUNDRY_DIR])
            .await?
            .into_iter()
            .filter(|path| !path.ends_with('/'))
            .collect();
    let modified = nul_separated_paths(
        shell,
        worktree,
        &[
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            "--diff-filter=MT",
            "HEAD",
            "--",
            FOUNDRY_DIR,
        ],
    )
    .await?;
    Ok(UnlandedFoundryFiles {
        untracked,
        modified,
    })
}

/// Restore the modified tracked files in `unlanded` to HEAD and remove every
/// untracked and ignored file under [`FOUNDRY_DIR`], so the worktree can be
/// removed.
///
/// Agents keep their scratch outside the repository, so whatever is here is
/// neither project work nor run evidence: it never lands, and the worktree is
/// about to go.
pub(crate) async fn clean_foundry_dir(
    shell: &dyn ShellGateway,
    worktree: &Path,
    unlanded: &UnlandedFoundryFiles,
) -> Result<()> {
    if !unlanded.modified.is_empty() {
        let mut args = vec!["--literal-pathspecs", "checkout", "HEAD", "--"];
        args.extend(unlanded.modified.iter().map(String::as_str));
        checked(shell, worktree, &args).await?;
    }
    checked(shell, worktree, &["clean", "-fdx", "--", FOUNDRY_DIR]).await?;
    Ok(())
}

/// Push the task branch somewhere durable, falling back to a local bundle.
///
/// The push runs the repository's pre-push hook, so it gets the limit derived
/// from the worktree's required gates ([`GitHookTimeout::for_tree`]). A push
/// that fails, or is still running at that limit, falls back to the bundle:
/// the work stays durable either way.
///
/// Returns the ref by which the work can be recovered: a branch name, or
/// `bundle:{path}` for a bundle written under `preserved`.
pub(crate) async fn preserve(
    shell: &dyn ShellGateway,
    preserved: &Path,
    worktree: &Path,
    project: &str,
    branch: &str,
) -> Result<String> {
    let timeout = GitHookTimeout::for_tree(worktree);
    match run_with_hook_timeout(shell, worktree, &["push", "-u", "origin", branch], &timeout).await
    {
        Ok(push) if push.success => return Ok(branch.to_string()),
        Ok(_) => {}
        Err(error) if error.downcast_ref::<GitCommandTimedOut>().is_some() => {
            tracing::warn!(
                %project,
                %branch,
                error = %error,
                "preservation push timed out; preserving the task branch as a local bundle instead"
            );
        }
        Err(error) => return Err(error),
    }

    let dir = preserved.join(project);
    foundry_sdk::files::create_dir_all(&dir)?;
    let bundle = dir.join(format!("{}.bundle", branch.replace('/', "-")));
    let bundle_text = bundle.to_string_lossy().to_string();
    // Record HEAD alongside the branch. A bundle carrying only
    // `refs/heads/<branch>` advertises no HEAD, so neither `git clone` nor a
    // bare `git fetch` can resolve it — which is what made this fallback a
    // dead end for anyone, human or machine, trying to recover the work.
    checked(shell, worktree, &["bundle", "create", &bundle_text, "HEAD", branch]).await?;
    Ok(format!("bundle:{bundle_text}"))
}

pub(crate) async fn remove_workspace(shell: &dyn ShellGateway, checkout: &Path, worktree: &Path) {
    let worktree_text = worktree.to_string_lossy().to_string();
    // Best-effort: a task already landed (or was preserved) by the time we
    // reach here; a leaked worktree is cleaned up on a later run and must
    // not fail an already-completed task.
    // Owner removal: FinalizeTask or DisposeCampaignWork finalizes its own workspace.
    run_best_effort(shell, checkout, &["worktree", "remove", &worktree_text]).await;
}

/// Tear down a worktree and its branch without preserving anything.
///
/// Used only when the operator explicitly asked to discard. The remote branch
/// is deliberately left alone: if a previous cycle already pushed one, it is
/// the audit trail for work that did reach a durable ref, and a discard of
/// *uncommitted* work has no business deleting it.
pub(crate) async fn discard_workspace(
    shell: &dyn ShellGateway,
    checkout: &Path,
    worktree: &Path,
    branch: &str,
) {
    let worktree_text = worktree.to_string_lossy().to_string();
    // Owner removal: DisposeCampaignWork discards its cancelled cycle on operator request.
    run_best_effort(shell, checkout, &["worktree", "remove", "--force", &worktree_text]).await;
    run_best_effort(shell, checkout, &["branch", "-D", branch]).await;
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::gateway::fakes::{FakeShellGateway, exited, printed};

    use super::*;

    #[test]
    fn slug_lowercases_and_replaces_non_alphanumerics() {
        assert_eq!(slug("Foundry CLI"), "foundry-cli");
        assert_eq!(slug("_leading-and-trailing_"), "leading-and-trailing");
        assert_eq!(slug("backend-ort"), "backend-ort");
    }

    #[test]
    fn workspace_paths_agree_between_path_and_branch() {
        let (path, branch) = task_workspace_paths(Path::new("/worktrees"), "Backend ORT", "abc123");
        assert_eq!(path, Path::new("/worktrees/backend-ort/abc123"));
        assert_eq!(branch, "foundry-task/backend-ort-abc123");
    }

    #[test]
    fn every_cycle_of_a_campaign_is_recognised_as_its_own() {
        let cycle_one = campaign_workspace_id("Ship Billing", 1, "evt_abcdef123456");
        let cycle_two = campaign_workspace_id("Ship Billing", 2, "evt_999999888888");

        assert_eq!(cycle_one, "ship-billing-c1-abcdef");
        assert_eq!(cycle_two, "ship-billing-c2-999999");
        assert!(is_campaign_workspace("Ship Billing", &cycle_one));
        assert!(is_campaign_workspace("ship-billing", &cycle_two));
    }

    /// The case that makes this a parser instead of a `starts_with`: campaign
    /// `ship` and campaign `ship-c2` produce ids sharing the prefix `ship-c`.
    /// Cancelling one must never dispose of the other's work.
    #[test]
    fn a_campaign_never_claims_a_similarly_named_campaigns_workspace() {
        let ship = campaign_workspace_id("ship", 2, "evt_abcdef123456");
        let ship_c2 = campaign_workspace_id("ship-c2", 1, "evt_999999888888");

        assert_eq!(ship, "ship-c2-abcdef");
        assert_eq!(ship_c2, "ship-c2-c1-999999");

        assert!(is_campaign_workspace("ship", &ship));
        assert!(is_campaign_workspace("ship-c2", &ship_c2));
        assert!(!is_campaign_workspace("ship", &ship_c2));
        assert!(!is_campaign_workspace("ship-c2", &ship));
    }

    #[test]
    fn a_non_campaign_workspace_is_never_claimed() {
        // Plain task worktrees are named from the run id alone.
        assert!(!is_campaign_workspace("ship", &run_workspace_id("evt_abcdef123456")));
        assert!(!is_campaign_workspace("ship", "ship-cabc-123456"));
        assert!(!is_campaign_workspace("ship", "ship-c1"));
        assert!(!is_campaign_workspace("ship", "ship-c1-"));
    }

    /// A re-dispatched cycle must not collide with the worktree its earlier
    /// attempt left behind — `prepare_task_workspace` bails on an existing path.
    #[test]
    fn a_re_dispatched_cycle_gets_a_distinct_id() {
        let first = campaign_workspace_id("c", 3, "evt_aaaaaaaaaaaa");
        let second = campaign_workspace_id("c", 3, "evt_bbbbbbbbbbbb");
        assert_ne!(first, second);
        assert!(first.starts_with("c-c3-"));
        assert!(second.starts_with("c-c3-"));
    }

    #[test]
    fn non_campaign_workspace_id_is_the_run_id_fragment() {
        assert_eq!(run_workspace_id("evt_abcdef1234567890"), "abcdef123456");
        assert_eq!(run_workspace_id("short"), "short");
    }

    // --- failure detail stays bounded --------------------------------------

    /// What git's stderr looked like on 2026-10-25: a pre-push hook's whole
    /// validation output, then git's own verdict on the last lines.
    fn flooded_push_stderr() -> String {
        let hook =
            "validate: ✓ renders the reading screen without layout shift (12 ms)\n".repeat(6_000);
        format!(
            "{hook}client_loop: send disconnect: Broken pipe\n\
             send-pack: unexpected disconnect while reading sideband packet\n\
             fatal: the remote end hung up unexpectedly\n"
        )
    }

    #[tokio::test]
    async fn a_git_failure_with_flooded_stderr_keeps_its_final_lines() {
        let stderr = flooded_push_stderr();
        assert!(stderr.len() > 400_000, "fixture must match the incident's scale");
        let shell = FakeShellGateway::failure(stderr);

        let error = checked(&*shell, Path::new("/repo"), &["push", "origin", "next"])
            .await
            .unwrap_err()
            .to_string();

        assert!(error.starts_with("git push origin next failed (1): "), "{error}");
        assert!(error.ends_with("fatal: the remote end hung up unexpectedly"), "{error}");
        assert!(error.contains("client_loop: send disconnect: Broken pipe"));
        assert!(error.contains("bytes omitted"), "the cut must be visible: {error}");
        assert!(error.len() <= GIT_FAILURE_DETAIL_BYTES + 128, "{} bytes", error.len());
    }

    #[tokio::test]
    async fn a_git_failure_with_short_stderr_is_reported_whole() {
        let shell = FakeShellGateway::failure("error: failed to push some refs to 'origin'\n");

        let error = checked(&*shell, Path::new("/repo"), &["push", "origin", "main"])
            .await
            .unwrap_err()
            .to_string();

        assert_eq!(
            error,
            "git push origin main failed (1): error: failed to push some refs to 'origin'"
        );
    }

    // --- what lands from .foundry -------------------------------------------

    const ADD_ALL: &str = "add -A -- .";
    const RESET_FOUNDRY: &str = "reset -q HEAD -- .foundry";
    const LIST_DELETED: &str = "diff --name-only -z --diff-filter=D -- .foundry";
    const COMMIT: &str = "commit -m feat(p): automated task";

    /// Git in a worktree with changes. `deleted` is its `-z` list of tracked
    /// `.foundry` files that are gone; `staged` is whether anything is left
    /// in the index once `.foundry` is back at `HEAD`.
    fn dirty_worktree(deleted: &'static str, staged: bool) -> Arc<FakeShellGateway> {
        FakeShellGateway::answering(move |call| {
            Ok(match call.args().as_slice() {
                ["status", "--porcelain"] => printed(" M src/lib.rs\n?? .foundry/\n"),
                ["add", "-A", "--", "."]
                | ["reset", "-q", "HEAD", "--", ".foundry"]
                | ["--literal-pathspecs", "rm", "--cached", "--quiet", "--", ..] => printed(""),
                [
                    "diff",
                    "--name-only",
                    "-z",
                    "--diff-filter=D",
                    "--",
                    ".foundry",
                ] => printed(deleted),
                ["diff", "--cached", "--quiet"] => exited(i32::from(staged), ""),
                ["commit", "-m", _] => printed("[main abc1234] committed\n"),
                other => panic!("unexpected git {other:?}"),
            })
        })
    }

    fn sent(shell: &FakeShellGateway) -> Vec<String> {
        shell.invocations().iter().map(|call| call.args.join(" ")).collect()
    }

    /// New and edited `.foundry` files never land, even when the agent staged
    /// them: everything is staged, then `.foundry` in the index goes back to
    /// `HEAD`. No command excludes `.foundry` by pathspec: once a repository
    /// ignored it, `git add` with one exited 1 ("paths are ignored") and every
    /// task failed at commit (Bedrock, 2026-10-11).
    #[tokio::test]
    async fn new_and_edited_dot_foundry_files_are_put_back_to_head_after_staging() {
        let shell = dirty_worktree("", true);

        stage_all_but_foundry_dir(&*shell, Path::new("/worktree")).await.unwrap();

        assert_eq!(sent(&shell), [ADD_ALL, RESET_FOUNDRY, LIST_DELETED], "nothing is unstaged");
    }

    /// Deleting tracked `.foundry` content is how a task cleans legacy files
    /// out of a project, so exactly those paths are staged again, whatever
    /// characters their names hold.
    #[tokio::test]
    async fn deleted_tracked_dot_foundry_files_are_staged_as_deletions() {
        let shell = dirty_worktree(".foundry/old.json\0.foundry/logs/a *\n[1].log\0", true);

        stage_all_but_foundry_dir(&*shell, Path::new("/worktree")).await.unwrap();

        let calls = shell.invocations();
        assert_eq!(calls.len(), 4);
        assert_eq!(
            calls[3].args,
            [
                "--literal-pathspecs",
                "rm",
                "--cached",
                "--quiet",
                "--",
                ".foundry/old.json",
                ".foundry/logs/a *\n[1].log",
            ]
        );
    }

    /// Staging that did not finish could leave `.foundry` content in the
    /// index, so nothing is committed after it.
    #[tokio::test]
    async fn a_failed_staging_step_commits_nothing() {
        for failing in [ADD_ALL, RESET_FOUNDRY, LIST_DELETED] {
            let shell = FakeShellGateway::answering(move |call| {
                Ok(match call.args.join(" ") {
                    command if command == failing => exited(128, "fatal: index.lock exists\n"),
                    command if command == "status --porcelain" => printed("?? new.txt\n"),
                    _ => printed(""),
                })
            });

            let error = commit_worktree(&*shell, Path::new("/worktree"), "p").await.unwrap_err();

            assert!(error.to_string().contains(&format!("git {failing} failed (128)")), "{error}");
            assert_eq!(sent(&shell).last().map(String::as_str), Some(failing));
        }
    }

    #[tokio::test]
    async fn a_worktree_is_committed_only_when_something_outside_dot_foundry_is_staged() {
        let changed = dirty_worktree("", true);
        assert!(commit_worktree(&*changed, Path::new("/worktree"), "p").await.unwrap());
        assert_eq!(sent(&changed).last().map(String::as_str), Some(COMMIT));

        let only_foundry = dirty_worktree("", false);
        assert!(!commit_worktree(&*only_foundry, Path::new("/worktree"), "p").await.unwrap());
        assert!(!sent(&only_foundry).iter().any(|command| command.starts_with("commit")));

        let clean = FakeShellGateway::success();
        assert!(!commit_worktree(&*clean, Path::new("/worktree"), "p").await.unwrap());
        assert_eq!(sent(&clean), ["status --porcelain"]);
    }

    /// Untracked and ignored files are listed alike (no `--exclude-standard`).
    /// A nested repository (`path/`) is left out, as `git clean -f` leaves it.
    #[tokio::test]
    async fn unlanded_dot_foundry_files_are_the_untracked_and_the_edited_ones() {
        let shell = FakeShellGateway::answering(|call| {
            Ok(match call.args().as_slice() {
                ["ls-files", "--others", "-z", "--", ".foundry"] => {
                    printed(".foundry/logs/1 a.log\0.foundry/checkout/\0.foundry/result.json\0")
                }
                [
                    "diff",
                    "--name-only",
                    "-z",
                    "--no-renames",
                    "--diff-filter=MT",
                    "HEAD",
                    "--",
                    ".foundry",
                ] => printed(".foundry/proof.json\0"),
                other => panic!("unexpected git {other:?}"),
            })
        });

        let unlanded = unlanded_foundry_files(&*shell, Path::new("/worktree")).await.unwrap();

        assert_eq!(unlanded.untracked, [".foundry/logs/1 a.log", ".foundry/result.json"]);
        assert_eq!(unlanded.modified, [".foundry/proof.json"]);
    }

    /// Edited tracked files go back to `HEAD` before everything else under
    /// `.foundry` is removed, ignored files too, so Git will remove the worktree.
    #[tokio::test]
    async fn cleaning_dot_foundry_restores_edits_and_removes_the_rest() {
        const CLEAN: &str = "clean -fdx -- .foundry";
        let edited = UnlandedFoundryFiles {
            untracked: vec![".foundry/new.log".to_string()],
            modified: vec![".foundry/a.json".to_string(), ".foundry/b.json".to_string()],
        };
        let shell = FakeShellGateway::success();
        clean_foundry_dir(&*shell, Path::new("/worktree"), &edited).await.unwrap();
        assert_eq!(
            sent(&shell),
            [
                "--literal-pathspecs checkout HEAD -- .foundry/a.json .foundry/b.json",
                CLEAN
            ]
        );

        let shell = FakeShellGateway::success();
        clean_foundry_dir(&*shell, Path::new("/worktree"), &UnlandedFoundryFiles::default())
            .await
            .unwrap();
        assert_eq!(sent(&shell), [CLEAN]);
    }
}
