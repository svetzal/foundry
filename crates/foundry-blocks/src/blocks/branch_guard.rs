//! After the maintain agent finishes, put the checkout back on its configured
//! branch.
//!
//! An agent sometimes creates a working branch, commits there, and stops. The
//! next nightly's validation then refuses the checkout ("wrong branch") and
//! the project goes unmaintained until a human notices. This guard runs right
//! after the agent:
//!
//! - on the configured branch: nothing to do;
//! - on another branch (or a detached `HEAD`) that fast-forwards the
//!   configured branch: move the configured branch to it, check it out, and
//!   delete the agent's branch;
//! - otherwise: report failure with the reason, and leave the checkout for a
//!   human.
//!
//! Nothing here rewrites history or forces anything: the configured branch
//! only ever moves forward, and the agent branch is deleted with `-d`, which
//! Git refuses unless it is merged.

use std::path::Path;

use crate::gateway::ShellGateway;

/// What the guard found and did.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum BranchGuard {
    /// Already on the configured branch.
    OnBranch,
    /// The branch could not be read (not a Git checkout, or Git failed); the
    /// guard did nothing. Validation checks the branch before the next run.
    Unknown(String),
    /// The configured branch was fast-forwarded to the agent's commits and
    /// checked out. `from` is where the agent left `HEAD`.
    Restored { from: String },
    /// The checkout is not on the configured branch and could not be put
    /// back safely. The run must fail with this reason.
    Failed(String),
}

/// Make sure the checkout at `path` is on `branch` after an agent run.
pub(super) async fn restore_configured_branch(
    shell: &dyn ShellGateway,
    path: &Path,
    branch: &str,
) -> BranchGuard {
    let current =
        match shell.run(path, "git", &["rev-parse", "--abbrev-ref", "HEAD"], None, None).await {
            Ok(r) if r.success => r.stdout.lines().next().unwrap_or("").trim().to_string(),
            Ok(r) => return BranchGuard::Unknown(r.stderr.trim().to_string()),
            Err(e) => return BranchGuard::Unknown(e.to_string()),
        };
    if current.is_empty() {
        return BranchGuard::Unknown("git reported no branch".to_string());
    }
    if current == branch {
        return BranchGuard::OnBranch;
    }
    let from = if current == "HEAD" {
        "a detached HEAD".to_string()
    } else {
        current.clone()
    };

    // Exit 0: `branch` is an ancestor of HEAD, so moving it is a fast-forward.
    // Exit 1: it is not. Anything else: Git could not tell.
    match shell
        .run(path, "git", &["merge-base", "--is-ancestor", branch, "HEAD"], None, None)
        .await
    {
        Ok(r) if r.exit_code == 0 => {}
        Ok(r) if r.exit_code == 1 => {
            return BranchGuard::Failed(format!(
                "the agent left the checkout on {from}, which does not fast-forward {branch}; \
                 left for a human"
            ));
        }
        Ok(r) => {
            return BranchGuard::Failed(format!(
                "the agent left the checkout on {from}; could not compare it with {branch}: {}",
                r.stderr.trim()
            ));
        }
        Err(e) => {
            return BranchGuard::Failed(format!(
                "the agent left the checkout on {from}; could not compare it with {branch}: {e}"
            ));
        }
    }

    // Move the configured branch (not checked out, so `-f` only updates the
    // ref) and switch to it. HEAD's commit does not change, so any uncommitted
    // work the agent left stays in the working tree for the commit step.
    for args in [
        vec!["branch", "-f", branch, "HEAD"],
        vec!["checkout", branch],
    ] {
        match shell.run(path, "git", &args, None, None).await {
            Ok(r) if r.success => {}
            Ok(r) => {
                return BranchGuard::Failed(format!(
                    "the agent left the checkout on {from}; git {} failed: {}",
                    args.join(" "),
                    r.stderr.trim()
                ));
            }
            Err(e) => {
                return BranchGuard::Failed(format!(
                    "the agent left the checkout on {from}; git {} failed: {e}",
                    args.join(" ")
                ));
            }
        }
    }

    if current != "HEAD" {
        match shell.run(path, "git", &["branch", "-d", &current], None, None).await {
            Ok(r) if r.success => {}
            // Best-effort: the checkout is already back on the configured
            // branch with the agent's commits; a leftover (merged) branch name
            // blocks nothing. Logged so it can be cleaned up.
            Ok(r) => {
                tracing::warn!(branch = %current, stderr = %r.stderr.trim(), "could not delete agent branch");
            }
            Err(e) => {
                tracing::warn!(branch = %current, error = %e, "could not delete agent branch");
            }
        }
    }

    tracing::warn!(from = %from, %branch, "agent left the configured branch; fast-forwarded it back");
    BranchGuard::Restored { from }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use crate::gateway::fakes::{FakeShellGateway, exited, printed};

    use super::{BranchGuard, restore_configured_branch};

    /// Git in a checkout the agent left on `current` (`HEAD` when detached).
    /// `ahead` is whether its commit has `main` as an ancestor.
    fn left_on(current: &'static str, ahead: bool) -> Arc<FakeShellGateway> {
        FakeShellGateway::answering(move |call| {
            assert_eq!(call.command, "git");
            Ok(match call.args().as_slice() {
                ["rev-parse", "--abbrev-ref", "HEAD"] => printed(format!("{current}\n")),
                ["merge-base", "--is-ancestor", "main", "HEAD"] => exited(i32::from(!ahead), ""),
                ["branch", "-f", "main", "HEAD"] => printed(""),
                ["checkout", "main"] => printed("Your branch is ahead of 'origin/main'.\n"),
                ["branch", "-d", branch] => printed(format!("Deleted branch {branch}.\n")),
                other => panic!("unexpected git {other:?}"),
            })
        })
    }

    async fn restore(shell: &FakeShellGateway) -> (BranchGuard, Vec<String>) {
        let guard = restore_configured_branch(shell, Path::new("/repo"), "main").await;
        let sent = shell.invocations().iter().map(|call| call.args.join(" ")).collect();
        (guard, sent)
    }

    #[tokio::test]
    async fn on_the_configured_branch_nothing_happens() {
        let (guard, sent) = restore(&left_on("main", true)).await;
        assert_eq!(guard, BranchGuard::OnBranch);
        assert_eq!(sent, ["rev-parse --abbrev-ref HEAD"]);
    }

    /// The configured branch moves to the agent's commit before it is checked
    /// out, so the checkout changes no file: work the agent left uncommitted
    /// survives. Neither step forces the working tree, and `-d` lets Git
    /// refuse to delete a branch that is not merged.
    #[tokio::test]
    async fn agent_branch_that_fast_forwards_is_merged_back_and_deleted() {
        // reaction_new on 2026-09-24: the agent created a branch and committed there.
        let (guard, sent) = restore(&left_on("chore/dependency-update-2026-09-24", true)).await;

        assert_eq!(
            guard,
            BranchGuard::Restored {
                from: "chore/dependency-update-2026-09-24".to_string()
            }
        );
        assert_eq!(
            sent[2..],
            [
                "branch -f main HEAD",
                "checkout main",
                "branch -d chore/dependency-update-2026-09-24",
            ]
        );
    }

    #[tokio::test]
    async fn detached_head_ahead_of_the_branch_is_fast_forwarded() {
        let (guard, sent) = restore(&left_on("HEAD", true)).await;

        assert_eq!(
            guard,
            BranchGuard::Restored {
                from: "a detached HEAD".to_string()
            }
        );
        assert_eq!(sent[2..], ["branch -f main HEAD", "checkout main"], "no branch to delete");
    }

    #[tokio::test]
    async fn diverged_agent_branch_fails_with_a_clear_reason_and_is_left_alone() {
        let (guard, sent) = restore(&left_on("agent-work", false)).await;

        let BranchGuard::Failed(reason) = guard else {
            panic!("diverged branch must fail: {guard:?}");
        };
        assert!(
            reason.contains("agent-work") && reason.contains("does not fast-forward main"),
            "{reason}"
        );
        assert_eq!(
            sent,
            [
                "rev-parse --abbrev-ref HEAD",
                "merge-base --is-ancestor main HEAD"
            ],
            "untouched"
        );
    }

    #[tokio::test]
    async fn not_a_git_checkout_is_unknown_not_a_failure() {
        for shell in [
            FakeShellGateway::failure("fatal: not a git repository"),
            FakeShellGateway::answering(|_| anyhow::bail!("No such file or directory")),
        ] {
            let (guard, _) = restore(&shell).await;
            assert!(matches!(guard, BranchGuard::Unknown(_)), "{guard:?}");
        }
    }

    /// Git moves the branch back without touching uncommitted work, and
    /// reports a diverged branch as scripted.
    #[tokio::test]
    #[ignore = "integration: real git"]
    async fn real_git_moves_back_with_uncommitted_work_and_refuses_a_diverged_branch() {
        use crate::blocks::test_helpers::git_repo::{CleanProcessShellGateway, commit, git, repo};
        let repo = repo();
        let work = &repo.work;
        let on_branch = |expected: &str| {
            assert_eq!(git(work, &["rev-parse", "--abbrev-ref", "HEAD"]), expected);
        };
        git(work, &["checkout", "-q", "-b", "agent-work"]);
        commit(work, "a.txt", "agent", "committed");
        let agent_tip = git(work, &["rev-parse", "HEAD"]);
        foundry_sdk::files::write(work.join("README.md"), "left uncommitted").unwrap();

        let guard = restore_configured_branch(&CleanProcessShellGateway, work, "main").await;

        assert!(matches!(guard, BranchGuard::Restored { .. }), "{guard:?}");
        on_branch("main");
        assert_eq!(git(work, &["rev-parse", "main"]), agent_tip, "main carries the commit");
        assert_eq!(git(work, &["branch", "--format=%(refname:short)"]), "main");
        assert_eq!(
            foundry_sdk::files::read_to_string(work.join("README.md")).unwrap(),
            "left uncommitted"
        );

        git(work, &["checkout", "-q", "README.md"]);
        git(work, &["checkout", "-q", "--detach"]);
        commit(work, "b.txt", "detached", "detached work");
        let guard = restore_configured_branch(&CleanProcessShellGateway, work, "main").await;
        assert!(matches!(guard, BranchGuard::Restored { .. }), "{guard:?}");
        on_branch("main");

        git(work, &["checkout", "-q", "-b", "agent-work", "HEAD^"]);
        commit(work, "c.txt", "agent", "diverged");
        let guard = restore_configured_branch(&CleanProcessShellGateway, work, "main").await;
        assert!(matches!(guard, BranchGuard::Failed(_)), "{guard:?}");
        on_branch("agent-work");
    }
}
