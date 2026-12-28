use foundry_sdk::files::FileProbe as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use anyhow::Result;
use foundry_sdk::event::{Event, EventType};
use foundry_sdk::gates::{GateDefinition, GateResult};
use foundry_sdk::payload::{
    LandBlocked, LoopContext, TaskReviewedPayload, TaskRunCompletedPayload, TaskVerdict,
    TrunkArrival, WorkspaceBase,
};
use foundry_sdk::registry::{ProjectEntry, Registry};
use foundry_sdk::task_block::{BlockKind, TaskBlock};

use crate::gateway::{ProcessShellGateway, ShellGateway};
use crate::git_hook_timeout::{GitCommandTimedOut, GitHookTimeout};
use crate::scratch::{self, PROOF_FILE};
use crate::workspace::{
    checked, checked_with_hook_timeout, clean_foundry_dir, commit_worktree, git_failure_detail,
    preserve, remove_workspace, run, run_best_effort, unlanded_foundry_files,
};

use super::SimulatedSuccess;

/// Commits every task result before terminal state, pushes non-complete work
/// to a durable preservation ref (or bundle), and fast-forwards complete
/// work onto the project's trunk branch — rebasing it onto trunk and
/// re-running the required gates first when trunk moved during the run.
///
/// A landing that is still blocked never rewrites the reviewer's verdict:
/// the result keeps it and records a typed `land_blocked` reason instead.
pub struct FinalizeTask {
    registry: Arc<RwLock<Registry>>,
    shell: Arc<dyn ShellGateway>,
    /// Where work that cannot be pushed is bundled.
    preserved: PathBuf,
}

impl FinalizeTask {
    pub fn new(registry: Arc<RwLock<Registry>>) -> Self {
        Self::with_shell(registry, Arc::new(ProcessShellGateway))
    }

    fn with_shell(registry: Arc<RwLock<Registry>>, shell: Arc<dyn ShellGateway>) -> Self {
        Self {
            registry,
            shell,
            preserved: crate::run_home::preserved_dir(),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn with_gateways(registry: Arc<RwLock<Registry>>, shell: Arc<dyn ShellGateway>) -> Self {
        Self::with_shell(registry, shell)
    }

    /// Bundle work that cannot be pushed under `preserved`.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_preserved(mut self, preserved: PathBuf) -> Self {
        self.preserved = preserved;
        self
    }
}

/// The run's scratch directory, when it holds early acceptance proof. The
/// directory is already in the evidence store and its proof names its logs by
/// absolute paths inside it, so it is the durable proof record as it stands.
fn proof_evidence(scratch: Option<&Path>) -> Option<String> {
    let scratch = scratch?;
    scratch
        .join(PROOF_FILE)
        .is_present_file()
        .then(|| scratch.to_string_lossy().into_owned())
}

/// Remove build output and oversized files from the run's scratch directory
/// before it settles in the evidence store. A trim failure keeps the
/// directory as it is; it never fails the task.
async fn trim_scratch(scratch: Option<PathBuf>) {
    let Some(scratch) = scratch else { return };
    let trimmed =
        tokio::task::spawn_blocking(move || scratch::trim(&scratch, scratch::KEPT_FILE_CAP_BYTES))
            .await;
    match trimmed {
        Ok(Ok(_)) => {}
        // Best-effort: the scratch directory is evidence, not deliverable work.
        Ok(Err(error)) => tracing::warn!(%error, "could not trim the run's scratch directory"),
        Err(error) => tracing::warn!(%error, "scratch trim task did not complete"),
    }
}

async fn branch_has_deliverable(
    shell: &dyn ShellGateway,
    checkout: &Path,
    base_branch: &str,
    task_branch: &str,
) -> Result<bool> {
    let count = checked(
        shell,
        checkout,
        &[
            "rev-list",
            "--count",
            &format!("{base_branch}..{task_branch}"),
        ],
    )
    .await?;
    Ok(count != "0")
}

/// Why one landing attempt did not fast-forward trunk.
enum LandAttemptError {
    /// Trunk is no longer an ancestor of the task branch: it moved while the
    /// task ran. Recoverable by rebasing.
    TrunkMoved,
    /// Anything else. Not retried.
    Blocked(LandBlocked, String),
}

/// The typed reason for a git error during landing: a hook-running command
/// still running at its derived limit is [`LandBlocked::GitHookTimedOut`],
/// anything else [`LandBlocked::GitFailed`].
fn git_land_blocked(error: &anyhow::Error) -> LandBlocked {
    if error.downcast_ref::<GitCommandTimedOut>().is_some() {
        LandBlocked::GitHookTimedOut
    } else {
        LandBlocked::GitFailed
    }
}

/// One attempt to fast-forward trunk onto the task branch.
///
/// Trunk movement is detected before the merge, so a moved trunk leaves the
/// registered checkout exactly as the pull left it.
///
/// The pull, merge and push can run the repository's hooks, so each runs
/// under the limit derived from the required gates of the tree it runs in
/// ([`GitHookTimeout::for_tree`]). After the fast-forward merge the checkout
/// holds the task's tree, so the push's limit comes from the task's gates.
///
/// When pushing, origin's trunk is the landing and the local merge only
/// stages it. A merge or push that fails, for any reason, puts the checkout's base
/// branch back where the merge found it ([`rewind_unpushed_merge`]). Left at
/// the task head, it would run ahead of origin: a later pull would fail as
/// diverged once origin moved, and a later cycle with nothing new would count
/// the unpushed work as already landed. Without push the local merge is the
/// landing and stays.
async fn land_on_trunk(
    shell: &dyn ShellGateway,
    checkout: &Path,
    base_branch: &str,
    task_branch: &str,
    push_enabled: bool,
) -> Result<(), LandAttemptError> {
    let git_failed = |error: anyhow::Error| {
        LandAttemptError::Blocked(git_land_blocked(&error), error.to_string())
    };
    let dirty = checked(shell, checkout, &["status", "--porcelain"]).await.map_err(git_failed)?;
    if !dirty.is_empty() {
        return Err(LandAttemptError::Blocked(
            LandBlocked::CheckoutNotReady,
            "registered checkout is dirty; preserved task branch instead of risking user work"
                .to_string(),
        ));
    }
    let current = checked(shell, checkout, &["branch", "--show-current"])
        .await
        .map_err(git_failed)?;
    if current != base_branch {
        return Err(LandAttemptError::Blocked(
            LandBlocked::CheckoutNotReady,
            format!("registered checkout is on '{current}', expected '{base_branch}'"),
        ));
    }
    if push_enabled {
        checked_with_hook_timeout(
            shell,
            checkout,
            &["pull", "--ff-only", "origin", base_branch],
            &GitHookTimeout::for_tree(checkout),
        )
        .await
        .map_err(git_failed)?;
    }
    let ancestry = run(shell, checkout, &["merge-base", "--is-ancestor", base_branch, task_branch])
        .await
        .map_err(git_failed)?;
    match ancestry.exit_code {
        0 => {}
        1 => return Err(LandAttemptError::TrunkMoved),
        code => {
            return Err(LandAttemptError::Blocked(
                LandBlocked::GitFailed,
                format!(
                    "git merge-base --is-ancestor failed ({code}): {}",
                    git_failure_detail(&ancestry.stderr)
                ),
            ));
        }
    }
    // The checkout is clean and on the base branch, so HEAD is the base.
    let pre_merge_head = if push_enabled {
        Some(checked(shell, checkout, &["rev-parse", "HEAD"]).await.map_err(git_failed)?)
    } else {
        None
    };
    if let Err(error) = checked_with_hook_timeout(
        shell,
        checkout,
        &["merge", "--ff-only", task_branch],
        &GitHookTimeout::for_tree(checkout),
    )
    .await
    {
        let (reason, detail) = (git_land_blocked(&error), error.to_string());
        // Git moves the ref before it runs the post-merge hook, so a merge
        // killed in that hook has already advanced the base. Rewinding a base
        // the merge never moved changes nothing.
        return Err(match &pre_merge_head {
            Some(head) => {
                rewind_unpushed_merge(shell, checkout, base_branch, head, reason, detail).await
            }
            None => LandAttemptError::Blocked(reason, detail),
        });
    }
    if let Some(pre_merge_head) = pre_merge_head
        && let Err(error) = checked_with_hook_timeout(
            shell,
            checkout,
            &["push", "origin", base_branch],
            &GitHookTimeout::for_tree(checkout),
        )
        .await
    {
        let (reason, detail) = (git_land_blocked(&error), error.to_string());
        return Err(rewind_unpushed_merge(
            shell,
            checkout,
            base_branch,
            &pre_merge_head,
            reason,
            detail,
        )
        .await);
    }
    Ok(())
}

/// Put the registered checkout's base branch back on `pre_merge_head` after
/// the landing merge or push failed, and return that failure's blocked reason.
///
/// `reset --keep` refuses rather than discard anything a hook wrote into the
/// checkout. A push that reached origin but still reported failure is safe to
/// rewind too: the local base is then behind origin, and the next
/// `pull --ff-only` catches up.
///
/// A reset that fails does not replace the push's reason. Its detail gains
/// what an operator must repair: the base left at the task head.
async fn rewind_unpushed_merge(
    shell: &dyn ShellGateway,
    checkout: &Path,
    base_branch: &str,
    pre_merge_head: &str,
    reason: LandBlocked,
    detail: String,
) -> LandAttemptError {
    match checked(shell, checkout, &["reset", "--keep", pre_merge_head]).await {
        Ok(_) => LandAttemptError::Blocked(reason, detail),
        Err(error) => {
            tracing::warn!(
                checkout = %checkout.display(),
                base_branch,
                pre_merge_head,
                %error,
                "could not reset the registered checkout after a failed landing push"
            );
            LandAttemptError::Blocked(
                reason,
                format!(
                    "{detail}; the registered checkout's '{base_branch}' was left at the task \
                     head, ahead of origin, and could not be reset to {pre_merge_head}: {error}"
                ),
            )
        }
    }
}

/// Most rebases one finalize may attempt: the first after trunk is found to
/// have moved, and one more only if it moved again during the gate re-run.
const MAX_REBASES: usize = 2;

/// What happened when finalize tried to put landing-eligible work on trunk.
struct Landing {
    /// `None` when the work landed.
    blocked: Option<(LandBlocked, String)>,
    /// Trunk commits the task branch lacked, oldest first.
    arrivals: Vec<TrunkArrival>,
    /// Why a rebase was needed, when one was.
    drift: Option<StartDrift>,
}

/// Why the task branch lacked trunk when finalize came to land it, read from
/// the start the run recorded ([`WorkspaceBase`]).
///
/// Reporting every rebase as "trunk advanced during the run" sent operators and
/// campaigns after a race that never happened when the run had simply started
/// from a stale continuation base.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartDrift {
    /// The run started on the trunk it observed, so trunk moved after it
    /// started.
    MovedDuringRun,
    /// The run started this many commits behind the trunk it observed.
    BehindAtStart(u64),
    /// The run recorded no start, so the cause cannot be told.
    Unrecorded,
}

impl StartDrift {
    async fn of(
        shell: &dyn ShellGateway,
        checkout: &Path,
        start: Option<&WorkspaceBase>,
    ) -> Result<Self> {
        let Some(start) = start else {
            return Ok(Self::Unrecorded);
        };
        let ancestry =
            run(shell, checkout, &["merge-base", "--is-ancestor", &start.trunk, &start.commit])
                .await?;
        match ancestry.exit_code {
            0 => Ok(Self::MovedDuringRun),
            1 => {
                let range = format!("{}..{}", start.commit, start.trunk);
                let behind = checked(shell, checkout, &["rev-list", "--count", &range]).await?;
                Ok(Self::BehindAtStart(behind.parse()?))
            }
            code => anyhow::bail!(
                "git merge-base --is-ancestor failed ({code}): {}",
                git_failure_detail(&ancestry.stderr)
            ),
        }
    }

    /// The typed reason and its wording for a rebase that conflicted.
    fn conflict(self) -> (LandBlocked, String) {
        match self {
            Self::MovedDuringRun => (
                LandBlocked::TrunkMovedConflict,
                "trunk advanced during the run and rebasing onto it conflicted".to_string(),
            ),
            Self::BehindAtStart(behind) => (
                LandBlocked::StaleBaseConflict,
                format!(
                    "the run started {behind} commit(s) behind trunk and rebasing onto trunk conflicted"
                ),
            ),
            Self::Unrecorded => (
                LandBlocked::TrunkMovedConflict,
                "trunk is ahead of the task branch and rebasing onto it conflicted (the run \
                 recorded no start, so whether trunk moved during the run is unknown)"
                    .to_string(),
            ),
        }
    }

    /// The typed reason and its wording for a clean rebase whose required
    /// gates then failed.
    fn gates_failed(self) -> (LandBlocked, String) {
        match self {
            Self::MovedDuringRun => {
                (LandBlocked::TrunkMovedGatesFailed, "trunk advanced during the run".to_string())
            }
            Self::BehindAtStart(behind) => (
                LandBlocked::StaleBaseGatesFailed,
                format!("the run started {behind} commit(s) behind trunk"),
            ),
            Self::Unrecorded => (
                LandBlocked::TrunkMovedGatesFailed,
                "trunk is ahead of the task branch (the run recorded no start, so whether \
                 trunk moved during the run is unknown)"
                    .to_string(),
            ),
        }
    }

    /// How the landed summary describes the trunk commits rebased onto.
    fn arrivals(self) -> &'static str {
        match self {
            Self::MovedDuringRun => "that arrived during the run",
            Self::BehindAtStart(_) => "that the run's starting base lacked",
            Self::Unrecorded => "that trunk held beyond the task branch",
        }
    }
}

/// Land the task branch, rebasing it onto trunk when trunk moved during the
/// run.
///
/// A moved trunk is ordinary on a shared repository and says nothing about
/// the work. The branch is rebased inside the task worktree, the required
/// gates are re-run on the rebased tree, and landing is retried. A conflicting
/// rebase or a red required gate stops there and the reviewed branch is
/// restored untouched, so what is preserved is exactly what was reviewed.
async fn land_with_rebase(
    shell: &dyn ShellGateway,
    checkout: &Path,
    worktree: &Path,
    base_branch: &str,
    task_branch: &str,
    push_enabled: bool,
    start: Option<&WorkspaceBase>,
) -> Landing {
    let mut arrivals = Vec::new();
    let mut reviewed_head: Option<String> = None;
    let mut drift: Option<StartDrift> = None;
    let mut rebases = 0;
    let blocked = loop {
        let blocked =
            match land_on_trunk(shell, checkout, base_branch, task_branch, push_enabled).await {
                Ok(()) => break None,
                Err(LandAttemptError::Blocked(reason, detail)) => (reason, detail),
                Err(LandAttemptError::TrunkMoved) => {
                    match trunk_arrivals(shell, checkout, base_branch, task_branch).await {
                        Ok(arrived) => arrivals.extend(arrived),
                        Err(error) => break Some((LandBlocked::GitFailed, error.to_string())),
                    }
                    if rebases == MAX_REBASES {
                        break Some((
                            LandBlocked::TrunkMovedRepeatedly,
                            format!("trunk moved again after {MAX_REBASES} rebases"),
                        ));
                    }
                    rebases += 1;
                    if reviewed_head.is_none() {
                        match checked(shell, worktree, &["rev-parse", "HEAD"]).await {
                            Ok(head) => reviewed_head = Some(head),
                            Err(error) => break Some((LandBlocked::GitFailed, error.to_string())),
                        }
                    }
                    // Only the first rebase can be owed to the start; trunk
                    // moving again after it is movement during the run.
                    let cause = match drift {
                        Some(StartDrift::Unrecorded) => StartDrift::Unrecorded,
                        Some(_) => StartDrift::MovedDuringRun,
                        None => match StartDrift::of(shell, checkout, start).await {
                            Ok(cause) => cause,
                            Err(error) => break Some((LandBlocked::GitFailed, error.to_string())),
                        },
                    };
                    drift.get_or_insert(cause);
                    match rebase_and_verify(shell, worktree, base_branch, cause).await {
                        Ok(()) => continue,
                        Err(blocked) => blocked,
                    }
                }
            };
        break Some(blocked);
    };
    if blocked.is_some()
        && let Some(head) = reviewed_head
    {
        restore_reviewed_head(shell, worktree, &head).await;
    }
    Landing {
        blocked,
        arrivals,
        drift,
    }
}

/// Commits on trunk that the task branch does not contain, oldest first.
async fn trunk_arrivals(
    shell: &dyn ShellGateway,
    checkout: &Path,
    base_branch: &str,
    task_branch: &str,
) -> Result<Vec<TrunkArrival>> {
    let log = checked(
        shell,
        checkout,
        &[
            "log",
            "--reverse",
            "--format=%H%x09%s",
            &format!("{task_branch}..{base_branch}"),
        ],
    )
    .await?;
    Ok(log
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let (commit, subject) = line.split_once('\t').unwrap_or((line, ""));
            TrunkArrival {
                commit: commit.to_string(),
                subject: subject.to_string(),
            }
        })
        .collect())
}

/// Rebase the task branch onto trunk inside its worktree, then re-run the
/// project's required gates on the rebased tree.
async fn rebase_and_verify(
    shell: &dyn ShellGateway,
    worktree: &Path,
    base_branch: &str,
    cause: StartDrift,
) -> Result<(), (LandBlocked, String)> {
    let rebase = run(shell, worktree, &["rebase", base_branch])
        .await
        .map_err(|error| (LandBlocked::GitFailed, error.to_string()))?;
    if !rebase.success {
        // Best-effort: the rebase already failed and the caller restores the
        // reviewed head; an abort that fails leaves nothing that restore does
        // not also reset.
        run_best_effort(shell, worktree, &["rebase", "--abort"]).await;
        let (reason, why) = cause.conflict();
        return Err((reason, format!("{why}: {}", git_failure_detail(&rebase.stderr))));
    }
    let failed = rerun_required_gates(shell, worktree, cause).await?;
    if failed.is_empty() {
        Ok(())
    } else {
        let (reason, why) = cause.gates_failed();
        Err((
            reason,
            format!(
                "{why}; the rebase was clean but required gate(s) failed on the rebased tree: {}",
                failed.join(", ")
            ),
        ))
    }
}

/// Re-run the required gates in `worktree`, returning the names of those that
/// failed, each with the paths of its full logs when they were written.
///
/// Gates are read from the rebased tree, so a gate definition trunk changed is
/// the one that runs. Fix commands are not run: a fix would edit the tree
/// after the commit being landed, so only a gate that passes as-is counts.
async fn rerun_required_gates(
    shell: &dyn ShellGateway,
    worktree: &Path,
    cause: StartDrift,
) -> Result<Vec<String>, (LandBlocked, String)> {
    let reason = cause.gates_failed().0;
    let gates: Vec<GateDefinition> = crate::gate_file::read_gates(worktree)
        .map_err(|error| (reason, format!("could not read the rebased tree's gates: {error}")))?
        .into_iter()
        .filter(|gate| gate.required)
        .map(|gate| GateDefinition {
            fix_command: None,
            ..gate
        })
        .collect();
    let run = crate::gate_runner::run_gates(&gates, worktree, shell)
        .await
        .map_err(|error| (reason, error.to_string()))?;
    Ok(run
        .results
        .into_iter()
        .filter(|gate| !gate.passed)
        .map(|gate| crate::gate_runner::describe_failed_gate(&gate))
        .collect())
}

/// Put the task branch back on the head the reviewer saw, so the preserved
/// branch matches what was already pushed.
async fn restore_reviewed_head(shell: &dyn ShellGateway, worktree: &Path, head: &str) {
    // Best-effort: the reviewed head is already durable on the preservation
    // ref pushed before landing; a failed local reset leaves only a rebased
    // local branch in a worktree that is about to be removed.
    run_best_effort(shell, worktree, &["reset", "--hard", head]).await;
}

fn enforce_gate_truth(payload: &TaskReviewedPayload) -> TaskVerdict {
    if payload.verdict.is_complete()
        && payload.gate_results.iter().any(|gate| gate.required && !gate.passed)
    {
        TaskVerdict::Defect {
            diagnosis: "reviewer returned complete while a required mechanical gate failed"
                .to_string(),
        }
    } else {
        payload.verdict.clone()
    }
}

/// Whether a reviewed task may be integrated into trunk.
///
/// `Complete` lands unconditionally, as it always has.
///
/// `Remainder` is the reviewer's term for a finite list of missing work on a
/// *converging* implementation — sound work that simply is not finished.
/// Withholding it accumulates a long-lived divergent branch, which is both a
/// trunk-based-development violation and the mechanism that strands whole
/// campaigns: nothing merges until some later cycle happens to return
/// `Complete`. It therefore lands too, but only against positive green
/// evidence — at least one required gate ran and every required gate passed —
/// so trunk is never made red by unfinished work. A `Remainder` with no
/// required gate to vouch for it stays preserved.
///
/// `Defect`, `BlockedOnDecision`, and `RunnerError` never land.
fn may_land(verdict: &TaskVerdict, gate_results: &[GateResult]) -> bool {
    match verdict {
        TaskVerdict::Complete => true,
        TaskVerdict::Remainder { .. } => {
            let mut required = gate_results.iter().filter(|gate| gate.required).peekable();
            required.peek().is_some() && required.all(|gate| gate.passed)
        }
        TaskVerdict::Defect { .. }
        | TaskVerdict::BlockedOnRecovery { .. }
        | TaskVerdict::BlockedOnDecision { .. }
        | TaskVerdict::RunnerError { .. } => false,
    }
}

fn task_location(context: &LoopContext) -> Result<(PathBuf, &str), String> {
    let worktree = context
        .task_worktree
        .as_deref()
        .map(PathBuf::from)
        .ok_or_else(|| "task finalization missing worktree".to_string())?;
    let branch = context
        .task_branch
        .as_deref()
        .ok_or_else(|| "task finalization missing branch".to_string())?;
    Ok((worktree, branch))
}

fn task_summary(
    verdict: &TaskVerdict,
    landed: bool,
    arrivals: usize,
    drift: Option<StartDrift>,
) -> String {
    let summary = match (landed, verdict) {
        (true, TaskVerdict::Remainder { gaps }) => {
            format!("converging task landed on trunk with {} gap(s) carried forward", gaps.len())
        }
        (true, _) => "task completed, reviewed, and landed".to_string(),
        (false, verdict) if verdict.is_complete() => {
            "task completed, reviewed, and required no landing".to_string()
        }
        (false, _) => "task stopped with a typed non-complete verdict; work preserved".to_string(),
    };
    if landed && arrivals > 0 {
        let which = drift.unwrap_or(StartDrift::MovedDuringRun).arrivals();
        format!("{summary} after rebasing onto {arrivals} trunk commit(s) {which}")
    } else {
        summary
    }
}

/// The summary for landing-eligible work kept off trunk. Names the reviewer's
/// verdict, which stands, and the typed reason landing was blocked.
fn blocked_summary(verdict: &TaskVerdict, reason: LandBlocked, detail: &str) -> String {
    format!(
        "{} work preserved but could not land on trunk ({reason}): {detail}",
        verdict.tag()
    )
}

fn run_completed(
    project: &str,
    landed: bool,
    summary: String,
    preservation_ref: Option<String>,
    verdict: TaskVerdict,
    context: LoopContext,
) -> TaskRunCompletedPayload {
    TaskRunCompletedPayload {
        project: project.to_string(),
        success: verdict.is_complete(),
        landed,
        summary,
        preservation_ref,
        land_blocked: None,
        proof_evidence: None,
        trunk_arrivals: Vec::new(),
        verdict,
        context,
        failure: foundry_sdk::gateway::AgentFailureMetadata::default(),
    }
}

/// A run that could not be finalized at all: nothing about the work is known.
fn runner_error(project: &str, detail: String, context: LoopContext) -> TaskRunCompletedPayload {
    run_completed(
        project,
        false,
        detail.clone(),
        None,
        TaskVerdict::RunnerError { detail },
        context,
    )
}

fn terminal_result(
    throttle: foundry_sdk::throttle::Throttle,
    result: &TaskRunCompletedPayload,
) -> anyhow::Result<foundry_sdk::task_block::TaskBlockResult> {
    super::emit_event_result(
        format!("{}: {}", result.project, result.summary),
        result.success,
        EventType::TaskRunCompleted,
        &result.project,
        throttle,
        result,
    )
}

async fn landed_commit_ref(shell: &dyn ShellGateway, checkout: &Path) -> Result<String> {
    checked(shell, checkout, &["rev-parse", "HEAD"]).await
}

/// What committing a task worktree produced.
struct Committed {
    /// The task branch carries commits trunk does not.
    deliverable: bool,
    /// Where non-landed work is durable: a branch, or `bundle:{path}`.
    /// `None` when the work is about to land, or there is nothing to keep.
    preservation_ref: Option<String>,
}

/// Commit the worktree and, when the work will not be offered to trunk,
/// preserve it.
///
/// Work that may land is not pushed here. The landing pushes trunk, and a
/// task branch pushed beside it only became a remote branch that someone had
/// to delete later (about 176 of them on GitHub by 2026-11-21). A landing
/// that is blocked preserves the branch then, from the worktree that is
/// still in place, after [`land_with_rebase`] restored the reviewed head.
async fn commit_and_preserve_if_needed(
    (shell, preserved): (&dyn ShellGateway, &Path),
    entry: &ProjectEntry,
    worktree: &Path,
    project: &str,
    branch: &str,
    offered_to_trunk: bool,
    verdict: &TaskVerdict,
) -> Result<Committed> {
    let _committed = commit_worktree(shell, worktree, project).await?;
    let checkout = Path::new(&entry.path);
    let deliverable = branch_has_deliverable(shell, checkout, &entry.branch, branch).await?;
    let lands = offered_to_trunk && deliverable;
    let preservation_ref = if !lands && (deliverable || !verdict.is_complete()) {
        Some(preserve(shell, preserved, worktree, project, branch).await?)
    } else {
        None
    };
    // Nothing under .foundry landed except deletions of tracked files. What
    // is left there is neither the task's work nor its evidence (agents keep
    // scratch outside the repository), so it is removed or restored and the
    // worktree can be removed.
    let unlanded = unlanded_foundry_files(shell, worktree).await?;
    let count = unlanded.untracked.len() + unlanded.modified.len();
    if count > 0 {
        tracing::warn!(%project, count, "discarding files under .foundry in the task worktree; they never land");
    }
    clean_foundry_dir(shell, worktree, &unlanded).await?;
    Ok(Committed {
        deliverable,
        preservation_ref,
    })
}

/// The result of landing-eligible work whose landing was blocked.
///
/// The work is preserved now, from the worktree that is still in place, after
/// [`land_with_rebase`] restored the reviewed head. The reviewer's verdict
/// stands; the run still did not deliver, so it is not a success until
/// reconciled. When preservation fails, the local task branch still holds the
/// work and the worktree stays, so nothing is lost.
async fn blocked_landing(
    (shell, preserved): (&dyn ShellGateway, &Path),
    checkout: &Path,
    worktree: &Path,
    (project, branch): (&str, &str),
    (reason, detail): (LandBlocked, &str),
    verdict: TaskVerdict,
    context: LoopContext,
) -> TaskRunCompletedPayload {
    let summary = blocked_summary(&verdict, reason, detail);
    let preservation_ref = match preserve(shell, preserved, worktree, project, branch).await {
        Ok(reference) => reference,
        Err(error) => {
            return runner_error(
                project,
                format!("{summary}; preserving the blocked work failed: {error}"),
                context,
            );
        }
    };
    // FinalizeTask owns the task workspace it is finalizing.
    remove_workspace(shell, checkout, worktree).await;
    let mut result =
        run_completed(project, false, summary, Some(preservation_ref), verdict, context);
    result.success = false;
    result.land_blocked = Some(reason);
    result
}

impl SimulatedSuccess for FinalizeTask {
    type Outcome = TaskRunCompletedPayload;

    fn simulate(&self, trigger: &Event) -> TaskRunCompletedPayload {
        let payload = trigger.parse_payload::<TaskReviewedPayload>().unwrap_or_else(|error| {
            TaskReviewedPayload {
                project: trigger.project.clone(),
                objective: String::new(),
                review: String::new(),
                gate_results: vec![],
                verdict: TaskVerdict::RunnerError {
                    detail: error.to_string(),
                },
                context: LoopContext::default(),
                failure: foundry_sdk::gateway::AgentFailureMetadata::default(),
            }
        });
        let verdict = enforce_gate_truth(&payload);
        TaskRunCompletedPayload {
            project: trigger.project.clone(),
            success: verdict.is_complete(),
            landed: false,
            summary: "dry-run task finalization".to_string(),
            preservation_ref: None,
            land_blocked: None,
            proof_evidence: None,
            trunk_arrivals: Vec::new(),
            verdict,
            context: payload.context,
            failure: payload.failure,
        }
    }

    fn success_events(&self, trigger: &Event, outcome: &TaskRunCompletedPayload) -> Vec<Event> {
        vec![super::event_from_infallible_payload(
            EventType::TaskRunCompleted,
            &trigger.project,
            trigger.throttle,
            outcome,
        )]
    }
}

impl TaskBlock for FinalizeTask {
    task_block_meta! {
        name: "Finalize Task",
        kind: Mutator,
        sinks_on: [TaskReviewed],
    }

    dry_run_via_simulation!();

    fn execute(&self, trigger: &Event) -> foundry_sdk::task_block::BlockFuture<'_> {
        let payload = parse_payload!(trigger, TaskReviewedPayload);
        let project = trigger.project.clone();
        let throttle = trigger.throttle;
        let registry = Arc::clone(&self.registry);
        let shell = Arc::clone(&self.shell);
        let preserved = self.preserved.clone();

        Box::pin(async move {
            let entry = super::read_registry(&registry)?
                .find_project(&project)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("project '{project}' not found"))?;
            // The provider failure that ended execution rides through to the
            // run's result, so the campaign can tell a run that never started.
            let carried = payload.failure.clone();
            let finish = |mut result: TaskRunCompletedPayload| {
                result.failure = carried.clone();
                terminal_result(throttle, &result)
            };
            let mut context = payload.context.clone();
            let (worktree, branch) = match task_location(&context) {
                Ok(location) => location,
                Err(detail) => {
                    return finish(runner_error(&project, detail, context));
                }
            };
            let checkout = Path::new(&entry.path);

            let scratch = context.scratch_dir.as_deref().map(PathBuf::from);
            trim_scratch(scratch.clone()).await;
            let proof_evidence = proof_evidence(scratch.as_deref());

            let verdict = enforce_gate_truth(&payload);
            let offered_to_trunk = may_land(&verdict, &payload.gate_results);
            let Committed {
                deliverable,
                preservation_ref,
            } = match commit_and_preserve_if_needed(
                (&*shell, &preserved),
                &entry,
                &worktree,
                &project,
                branch,
                offered_to_trunk,
                &verdict,
            )
            .await
            {
                Ok(result) => result,
                Err(error) => {
                    let mut result = runner_error(&project, error.to_string(), context);
                    result.proof_evidence = proof_evidence;
                    return finish(result);
                }
            };

            let mut arrivals = Vec::new();
            let mut drift = None;
            let landed = if offered_to_trunk && deliverable {
                let landing = land_with_rebase(
                    &*shell,
                    checkout,
                    &worktree,
                    &entry.branch,
                    branch,
                    entry.actions.push,
                    context.workspace_base.as_ref(),
                )
                .await;
                arrivals = landing.arrivals;
                drift = landing.drift;
                if let Some((reason, detail)) = landing.blocked {
                    let branch = branch.to_owned();
                    let mut result = blocked_landing(
                        (&*shell, &preserved),
                        checkout,
                        &worktree,
                        (&project, &branch),
                        (reason, &detail),
                        verdict,
                        context,
                    )
                    .await;
                    result.trunk_arrivals = arrivals;
                    result.proof_evidence = proof_evidence;
                    return finish(result);
                }
                true
            } else {
                false
            };
            context.task_preservation_ref.clone_from(&preservation_ref);
            let preservation_ref = if landed {
                Some(landed_commit_ref(&*shell, checkout).await?)
            } else {
                preservation_ref
            };

            // Ref deletion belongs to durable ledger settlement, which checks
            // ownership and fresh trunk proof and records each cleanup result.
            // FinalizeTask owns the task workspace it is finalizing.
            remove_workspace(&*shell, checkout, &worktree).await;
            let summary = task_summary(&verdict, landed, arrivals.len(), drift);
            let mut result =
                run_completed(&project, landed, summary, preservation_ref, verdict, context);
            result.trunk_arrivals = arrivals;
            result.proof_evidence = proof_evidence;
            finish(result)
        })
    }
}

#[cfg(test)]
mod tests {
    use foundry_sdk::files::FileProbe as _;
    use std::collections::VecDeque;
    use std::path::{Path, PathBuf};
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use anyhow::Result;
    use foundry_sdk::event::{Event, EventType};
    use foundry_sdk::gates::GateResult;
    use foundry_sdk::gateway::fakes::{FakeShellGateway, exited, printed};
    use foundry_sdk::gateway::{CommandResult, ShellGateway};
    use foundry_sdk::payload::{LoopContext, TaskReviewedPayload, TaskVerdict, WorkspaceBase};
    use foundry_sdk::registry::ProjectEntry;
    use foundry_sdk::task_block::{TaskBlock, TaskBlockResult};
    use foundry_sdk::test_support::MemoryDir;
    use foundry_sdk::throttle::Throttle;

    use super::super::test_helpers::git_repo::{CleanProcessShellGateway, git};
    use super::super::test_helpers::{project_entry, registry_with_entry};
    use super::{FinalizeTask, enforce_gate_truth, may_land};

    // --- pure decisions ----------------------------------------------------

    #[test]
    fn complete_verdict_cannot_override_failed_required_gate() {
        let payload = TaskReviewedPayload {
            project: "p".to_string(),
            objective: "do it".to_string(),
            review: String::new(),
            gate_results: vec![required_gate(false)],
            verdict: TaskVerdict::Complete,
            context: LoopContext::default(),
            failure: foundry_sdk::gateway::AgentFailureMetadata::default(),
        };
        assert!(matches!(enforce_gate_truth(&payload), TaskVerdict::Defect { .. }));
    }

    #[test]
    fn landing_policy_admits_only_converging_work_with_green_required_evidence() {
        let remainder = TaskVerdict::Remainder {
            gaps: vec!["gap".to_string()],
        };
        assert!(may_land(&TaskVerdict::Complete, &[]));
        assert!(may_land(&remainder, &[required_gate(true)]));
        // No required gate ran: nothing vouches for the unfinished work.
        assert!(!may_land(&remainder, &[]));
        assert!(!may_land(&remainder, &[required_gate(false)]));
        assert!(!may_land(&remainder, &[required_gate(true), required_gate(false)]));
        assert!(!may_land(
            &TaskVerdict::Defect {
                diagnosis: "bad".to_string()
            },
            &[required_gate(true)]
        ));
        assert!(!may_land(
            &TaskVerdict::BlockedOnDecision {
                finding: "f".to_string(),
                options: vec![]
            },
            &[required_gate(true)]
        ));
        assert!(!may_land(
            &TaskVerdict::RunnerError {
                detail: "d".to_string()
            },
            &[required_gate(true)]
        ));
    }

    // --- the reviewed task finalize receives --------------------------------

    fn required_gate(passed: bool) -> GateResult {
        GateResult {
            name: "test".to_string(),
            command: "cargo test".to_string(),
            passed,
            required: true,
            output: String::new(),
            exit_code: i32::from(!passed),
            duration_ms: None,
            fix_applied: false,
            logs: Vec::new(),
        }
    }

    fn reviewed(
        worktree: &Path,
        branch: &str,
        verdict: TaskVerdict,
        gate_results: Vec<GateResult>,
    ) -> Event {
        Event::new(
            EventType::TaskReviewed,
            "p".to_string(),
            Throttle::Full,
            Event::serialize_payload(&TaskReviewedPayload {
                project: "p".to_string(),
                objective: "finish".to_string(),
                review: String::new(),
                gate_results,
                verdict,
                context: LoopContext {
                    task_worktree: Some(worktree.to_string_lossy().to_string()),
                    task_branch: Some(branch.to_string()),
                    ..LoopContext::default()
                },
                failure: foundry_sdk::gateway::AgentFailureMetadata::default(),
            })
            .unwrap(),
        )
    }

    /// `event` with the start workspace preparation recorded.
    fn started_on(mut event: Event, start: &WorkspaceBase) -> Event {
        event.payload["workspace_base"] = serde_json::to_value(start).unwrap();
        event
    }

    /// `event` with the run's scratch directory recorded, as Execute Plan
    /// records it.
    fn with_scratch(mut event: Event, scratch: &Path) -> Event {
        event.payload["scratch_dir"] = serde_json::json!(scratch.to_string_lossy());
        event
    }

    fn remainder(gap: &str) -> TaskVerdict {
        TaskVerdict::Remainder {
            gaps: vec![gap.to_string()],
        }
    }

    fn defect() -> TaskVerdict {
        TaskVerdict::Defect {
            diagnosis: "not yet".to_string(),
        }
    }

    fn entry(checkout: &Path, push: bool) -> ProjectEntry {
        let mut entry = project_entry("p", checkout.to_str().unwrap());
        entry.actions.push = push;
        entry
    }

    // --- Git as finalize sees it --------------------------------------------

    const BRANCH: &str = "foundry-task/work";
    /// Where trunk was when the run started.
    const TRUNK: &str = "trunk0";
    /// The task branch's commit.
    const TASK: &str = "task0";
    /// The commit finalize makes of what the agent left uncommitted.
    const COMMITTED: &str = "task1";
    /// The command of the one required gate in the project's gate file.
    const GATE: &str = "check the rebased tree";

    /// `(commit, subject)` of a commit another session pushed to trunk.
    type TrunkCommit = (&'static str, &'static str);

    const NOTES: TrunkCommit = ("trunk1", "docs: add notes");

    /// What makes one landing different. The default is a task branch one
    /// commit ahead of an unmoved trunk, in a project Foundry does not push.
    #[derive(Clone, Default)]
    #[allow(
        clippy::struct_excessive_bools,
        reason = "each names one independent condition"
    )]
    struct Scenario {
        push: bool,
        /// The task branch has no commit of its own.
        nothing_to_land: bool,
        /// `git status --porcelain` in the task worktree.
        uncommitted: &'static str,
        /// Untracked files the agent left under `.foundry`, as Git's `-z` list.
        stray: &'static str,
        /// Tracked files the agent edited under `.foundry`, as Git's `-z` list.
        edited: &'static str,
        /// `git status --porcelain` in the registered checkout.
        checkout_status: &'static str,
        /// What each successive pull finds that trunk has gained.
        arrivals: Vec<Vec<TrunkCommit>>,
        rebase_conflicts: bool,
        gate_fails: bool,
        /// What Git and the hooks print when the landing push fails.
        push_refused: Option<String>,
        /// `reset --keep` would discard an edit a hook made.
        rewind_refused: bool,
        worktree_stays: bool,
    }

    impl Scenario {
        /// A pushed project where each pull finds the next of `arrivals`.
        fn shared_trunk(arrivals: &[&[TrunkCommit]]) -> Self {
            Self {
                push: true,
                arrivals: arrivals.iter().map(|commits| commits.to_vec()).collect(),
                ..Self::default()
            }
        }
    }

    /// Where the scripted repository's refs are.
    #[derive(Clone, Debug)]
    struct Refs {
        /// `main` in the registered checkout.
        main: String,
        /// `main` on origin.
        origin_main: String,
        /// The task branch.
        task: String,
        /// The task branch on origin, once pushed.
        origin_task: Option<String>,
        /// Trunk commits the task branch does not contain, oldest first.
        lacking: Vec<TrunkCommit>,
    }

    /// A registered checkout and a task worktree in memory, and Git over them.
    struct LandingGit {
        shell: Arc<FakeShellGateway>,
        refs: Arc<Mutex<Refs>>,
        push: bool,
        checkout: PathBuf,
        worktree: PathBuf,
        preserved: PathBuf,
        dir: MemoryDir,
    }

    fn write_gates(tree: &Path, gates: &serde_json::Value) {
        let gates = serde_json::json!({ "gates": gates });
        foundry_sdk::files::write(tree.join(".hone-gates.json"), gates.to_string()).unwrap();
    }

    /// Answers the Git commands finalize issues for `scenario`, moving the
    /// refs as Git would, and the project's one required gate. Any other
    /// command fails the test.
    #[allow(
        clippy::too_many_lines,
        clippy::match_same_arms,
        reason = "the arms follow the order finalize sends its commands in"
    )]
    fn landing_git(scenario: Scenario) -> LandingGit {
        let dir = MemoryDir::new();
        let checkout = dir.path().join("checkout");
        let worktree = dir.path().join("worktree");
        for tree in [&checkout, &worktree] {
            foundry_sdk::files::create_dir_all(tree).unwrap();
            write_gates(
                tree,
                &serde_json::json!([{"name": "rebased", "command": GATE, "required": true}]),
            );
        }
        let refs = Arc::new(Mutex::new(Refs {
            main: TRUNK.to_string(),
            origin_main: TRUNK.to_string(),
            task: if scenario.nothing_to_land {
                TRUNK
            } else {
                TASK
            }
            .to_string(),
            origin_task: None,
            lacking: Vec::new(),
        }));
        let push = scenario.push;
        let arrivals = Mutex::new(VecDeque::from(scenario.arrivals.clone()));
        let leftovers = Mutex::new((scenario.stray, scenario.edited));
        let (state, checkout_dir, worktree_dir) =
            (Arc::clone(&refs), checkout.clone(), worktree.clone());
        let shell = FakeShellGateway::answering(move |call| {
            let mut refs = state.lock().unwrap();
            let refs = &mut *refs;
            let mut leftovers = leftovers.lock().unwrap();
            let in_worktree = Path::new(&call.working_dir) == worktree_dir;
            assert!(in_worktree || Path::new(&call.working_dir) == checkout_dir, "{call:?}");
            let args = call.args();
            if call.command == "sh" {
                assert!(in_worktree, "gates re-run on the rebased tree: {call:?}");
                assert_eq!(args, ["-c", GATE]);
                return Ok(exited(i32::from(scenario.gate_fails), ""));
            }
            assert_eq!(call.command, "git");
            Ok(match (in_worktree, args.as_slice()) {
                // Commit what the agent left in the worktree.
                (true, ["status", "--porcelain"]) => printed(scenario.uncommitted),
                (
                    true,
                    ["add", "-A", "--", "."]
                    | ["reset", "-q", "HEAD", "--", ".foundry"]
                    | [
                        "diff",
                        "--name-only",
                        "-z",
                        "--diff-filter=D",
                        "--",
                        ".foundry",
                    ],
                ) => printed(""),
                (true, ["diff", "--cached", "--quiet"]) => exited(1, ""),
                (true, ["commit", "-m", "feat(p): automated task"]) => {
                    refs.task = COMMITTED.to_string();
                    printed("[foundry-task/work task1] feat(p): automated task\n")
                }
                (false, ["rev-list", "--count", "main..foundry-task/work"]) => {
                    printed(if refs.task == TRUNK { "0\n" } else { "1\n" })
                }
                // Clear what never lands.
                (true, ["ls-files", "--others", "-z", "--", ".foundry"]) => printed(leftovers.0),
                (
                    true,
                    [
                        "diff",
                        "--name-only",
                        "-z",
                        "--no-renames",
                        "--diff-filter=MT",
                        "HEAD",
                        "--",
                        ".foundry",
                    ],
                ) => printed(leftovers.1),
                (true, ["--literal-pathspecs", "checkout", "HEAD", "--", paths @ ..]) => {
                    assert_eq!(paths, leftovers.1.split_terminator('\0').collect::<Vec<_>>());
                    leftovers.1 = "";
                    printed("")
                }
                (true, ["clean", "-fdx", "--", ".foundry"]) => {
                    leftovers.0 = "";
                    printed("Removing .foundry/\n")
                }
                // Land on trunk.
                (false, ["status", "--porcelain"]) => printed(scenario.checkout_status),
                (false, ["branch", "--show-current"]) => printed("main\n"),
                (false, ["pull", "--ff-only", "origin", "main"]) => {
                    let gained = arrivals.lock().unwrap().pop_front().unwrap_or_default();
                    if let Some((commit, _)) = gained.last() {
                        refs.main = (*commit).to_string();
                        refs.origin_main = (*commit).to_string();
                    }
                    refs.lacking.extend(gained);
                    printed("")
                }
                (false, ["merge-base", "--is-ancestor", "main", BRANCH]) => {
                    exited(i32::from(!refs.lacking.is_empty()), "")
                }
                (false, ["merge", "--ff-only", BRANCH]) => {
                    refs.main.clone_from(&refs.task);
                    // The checkout now holds the task's tree, its gates included.
                    foundry_sdk::files::write(
                        checkout_dir.join(".hone-gates.json"),
                        foundry_sdk::files::read(worktree_dir.join(".hone-gates.json"))?,
                    )?;
                    printed("Fast-forward\n")
                }
                (false, ["push", "origin", "main"]) => {
                    if let Some(stderr) = &scenario.push_refused {
                        exited(1, stderr)
                    } else {
                        refs.origin_main.clone_from(&refs.main);
                        printed("")
                    }
                }
                (false, ["reset", "--keep", commit]) if scenario.rewind_refused => exited(
                    128,
                    format!(
                        "error: Entry 'README.md' not uptodate. Cannot merge.\n\
                         fatal: Could not reset index file to revision '{commit}'.\n"
                    ),
                ),
                (false, ["reset", "--keep", commit]) => {
                    refs.main = (*commit).to_string();
                    printed("")
                }
                (false, ["rev-parse", "HEAD"]) => printed(format!("{}\n", refs.main)),
                // Catch up with a trunk that moved.
                (
                    false,
                    [
                        "log",
                        "--reverse",
                        "--format=%H%x09%s",
                        "foundry-task/work..main",
                    ],
                ) => {
                    let lacking: Vec<String> = refs
                        .lacking
                        .iter()
                        .map(|(commit, subject)| format!("{commit}\t{subject}"))
                        .collect();
                    printed(lacking.join("\n"))
                }
                (true, ["rev-parse", "HEAD"]) => printed(format!("{}\n", refs.task)),
                // The run's start: `trunk` was observed, `commit` started from.
                (false, ["merge-base", "--is-ancestor", trunk, commit]) => {
                    exited(i32::from(trunk != commit), "")
                }
                (false, ["rev-list", "--count", "trunk0..trunk1"]) => printed("1\n"),
                (true, ["rebase", "main"]) if scenario.rebase_conflicts => exited(
                    1,
                    "Rebasing (1/1)\rerror: could not apply task0... task change\n\
                     hint: Resolve all conflicts manually\n",
                ),
                (true, ["rebase", "main"]) => {
                    refs.task = format!("{}+rebased", refs.task);
                    refs.lacking.clear();
                    printed("")
                }
                (true, ["rebase", "--abort"]) => printed(""),
                (true, ["reset", "--hard", commit]) => {
                    refs.task = (*commit).to_string();
                    printed("")
                }
                // Keep work that did not land, and drop the worktree.
                (true, ["push", "-u", "origin", BRANCH]) => {
                    refs.origin_task = Some(refs.task.clone());
                    printed("")
                }
                (true, ["bundle", "create", bundle, "HEAD", BRANCH]) => {
                    foundry_sdk::files::write(bundle, "# v2 git bundle\n")?;
                    printed("")
                }
                (false, ["worktree", "remove", path]) => {
                    assert_eq!(Path::new(path), worktree_dir);
                    if scenario.worktree_stays {
                        exited(1, "simulated cleanup failure")
                    } else if *leftovers == ("", "") {
                        foundry_sdk::files::remove_dir_all(path)?;
                        printed("")
                    } else {
                        exited(
                            128,
                            format!(
                                "fatal: '{path}' contains modified or untracked files, \
                                 use --force to delete it\n"
                            ),
                        )
                    }
                }
                other => panic!("unexpected git {other:?}"),
            })
        });
        LandingGit {
            shell,
            refs,
            push,
            checkout,
            worktree,
            preserved: dir.path().join("preserved"),
            dir,
        }
    }

    impl LandingGit {
        fn refs(&self) -> Refs {
            self.refs.lock().unwrap().clone()
        }

        /// The Git commands sent, in order, each as one line.
        fn sent(&self) -> Vec<String> {
            self.shell
                .invocations()
                .iter()
                .filter(|call| call.command == "git")
                .map(|call| call.args.join(" "))
                .collect()
        }

        /// How often exactly `command` was sent.
        fn count(&self, command: &str) -> usize {
            self.sent().iter().filter(|sent| *sent == command).count()
        }

        /// Assert `commands` were sent, each after the one before it.
        fn assert_order(&self, commands: &[&str]) {
            let sent = self.sent();
            let mut rest = sent.iter();
            for command in commands {
                assert!(rest.any(|sent| sent == command), "no '{command}' in order in {sent:#?}");
            }
        }

        fn gate_runs(&self) -> usize {
            self.shell.invocations().iter().filter(|call| call.command == "sh").count()
        }

        fn reviewed(&self, verdict: TaskVerdict, gates: Vec<GateResult>) -> Event {
            reviewed(&self.worktree, BRANCH, verdict, gates)
        }

        async fn finalize(&self, event: &Event) -> TaskBlockResult {
            self.finalize_through(self.shell.clone(), event).await
        }

        async fn finalize_through(
            &self,
            shell: Arc<dyn ShellGateway>,
            event: &Event,
        ) -> TaskBlockResult {
            let registry = registry_with_entry(entry(&self.checkout, self.push));
            FinalizeTask::with_gateways(registry, shell)
                .with_preserved(self.preserved.clone())
                .execute(event)
                .await
                .unwrap()
        }

        /// Finalize a reviewed-complete task that started on trunk as it was.
        async fn finalize_complete(&self) -> serde_json::Value {
            self.finalize_complete_from(Some(&WorkspaceBase {
                commit: TRUNK.to_string(),
                trunk: TRUNK.to_string(),
            }))
            .await
        }

        /// Finalize a reviewed-complete task whose preparation recorded `start`.
        async fn finalize_complete_from(&self, start: Option<&WorkspaceBase>) -> serde_json::Value {
            let mut event = self.reviewed(TaskVerdict::Complete, vec![]);
            if let Some(start) = start {
                event = started_on(event, start);
            }
            let result = self.finalize(&event).await;
            let payload = result.events[0].payload.clone();
            assert_eq!(result.success, payload["land_blocked"].is_null());
            payload
        }

        /// The work stayed off trunk as the reviewer saw it, on origin's copy
        /// of the task branch.
        fn assert_preserved_as_reviewed(&self, payload: &serde_json::Value) {
            assert_eq!(payload["landed"], false, "{payload}");
            assert_eq!(payload["success"], false, "{payload}");
            assert_eq!(payload["verdict"], "complete", "a blocked landing keeps the verdict");
            assert_eq!(payload["preservation_ref"], BRANCH);
            let refs = self.refs();
            assert_eq!(refs.task, TASK, "the preserved branch is the reviewed commit");
            assert_eq!(refs.origin_task.as_deref(), Some(TASK), "and it reached origin");
        }
    }

    /// The run started from a base that lacked [`NOTES`], which trunk held.
    fn stale_start() -> WorkspaceBase {
        WorkspaceBase {
            commit: TRUNK.to_string(),
            trunk: NOTES.0.to_string(),
        }
    }

    // --- landing and preservation by verdict ---------------------------------

    #[tokio::test]
    async fn cleanup_failure_is_logged_but_does_not_fail_an_already_landed_task() {
        let git = landing_git(Scenario {
            worktree_stays: true,
            ..Scenario::default()
        });

        let result = git.finalize(&git.reviewed(TaskVerdict::Complete, vec![])).await;

        assert!(
            result.success,
            "a failed best-effort cleanup must not fail an already-landed task"
        );
        assert_eq!(result.events[0].payload["landed"], true);
        assert_eq!(git.refs().main, TASK);
        assert!(git.worktree.present(), "the scenario's cleanup did fail");
    }

    /// A converging implementation with green required gates integrates rather
    /// than accumulating a divergent branch.
    #[tokio::test]
    async fn converging_remainder_with_green_required_gates_lands_on_trunk() {
        let git = landing_git(Scenario::default());
        let verdict = TaskVerdict::Remainder {
            gaps: vec![
                "queue-explain projection".to_string(),
                "CHANGELOG".to_string(),
            ],
        };

        let result = git.finalize(&git.reviewed(verdict, vec![required_gate(true)])).await;

        let payload = &result.events[0].payload;
        assert_eq!(payload["landed"], true);
        assert_eq!(
            payload["summary"],
            "converging task landed on trunk with 2 gap(s) carried forward"
        );
        // preservation_ref becomes the trunk commit, so the next campaign cycle
        // bases off trunk and sees no divergent accumulation.
        assert_eq!(payload["preservation_ref"], TASK);
        assert_eq!(git.refs().main, TASK);
        // The gaps must survive into the campaign's next formation prompt.
        assert_eq!(payload["gaps"][0], "queue-explain projection");
        assert!(!git.worktree.present(), "merged worktree should be removed");
        assert_eq!(git.refs().origin_task, None, "landing pushes trunk, never the task branch");
    }

    /// Green-gate evidence is the whole safety mechanism: without it, unfinished
    /// work must not reach trunk.
    #[tokio::test]
    async fn remainder_with_a_failed_required_gate_stays_preserved() {
        let git = landing_git(Scenario::default());

        let result = git
            .finalize(&git.reviewed(remainder("still red"), vec![required_gate(false)]))
            .await;

        assert_eq!(result.events[0].payload["landed"], false);
        assert_eq!(result.events[0].payload["preservation_ref"], BRANCH);
        let refs = git.refs();
        assert_eq!(refs.main, TRUNK, "a red required gate must not move trunk");
        assert_eq!(git.count("merge --ff-only foundry-task/work"), 0);
        assert_eq!(
            refs.origin_task.as_deref(),
            Some(TASK),
            "unlanded work must stay preserved on its branch"
        );
    }

    #[tokio::test]
    async fn noncomplete_task_commits_and_pushes_before_removing_worktree() {
        let git = landing_git(Scenario {
            nothing_to_land: true,
            uncommitted: "?? remainder.txt\n",
            ..Scenario::default()
        });

        let result = git.finalize(&git.reviewed(remainder("one gap"), vec![])).await;

        assert!(!result.success);
        assert_eq!(result.events[0].event_type, EventType::TaskRunCompleted);
        assert_eq!(result.events[0].payload["preservation_ref"], BRANCH);
        assert_eq!(result.events[0].payload["landed"], false);
        assert!(!git.worktree.present(), "worktree should be removed after durable push");
        git.assert_order(&[
            "add -A -- .",
            "commit -m feat(p): automated task",
            "push -u origin foundry-task/work",
            &format!("worktree remove {}", git.worktree.display()),
        ]);
        let refs = git.refs();
        assert_eq!(refs.origin_task.as_deref(), Some(COMMITTED), "the commit was pushed");
        assert_eq!(refs.main, TRUNK, "non-complete work leaked onto main");
    }

    #[tokio::test]
    async fn complete_task_lands_clean_branch_that_is_ahead_of_trunk() {
        let git = landing_git(Scenario::default());

        let result = git.finalize(&git.reviewed(TaskVerdict::Complete, vec![])).await;

        assert!(result.success);
        assert_eq!(result.events[0].payload["landed"], true);
        assert_eq!(result.events[0].payload["summary"], "task completed, reviewed, and landed");
        assert_eq!(result.events[0].payload["preservation_ref"], TASK);
        assert!(!git.worktree.present(), "landed worktree should be removed");
        assert_eq!(git.refs().main, TASK);
        assert_eq!(git.refs().origin_task, None, "landing pushes trunk, never the task branch");
        assert!(
            git.sent()
                .iter()
                .all(|sent| !sent.starts_with("push") && !sent.starts_with("pull")),
            "push is off for this project: {:#?}",
            git.sent()
        );
    }

    #[tokio::test]
    async fn complete_task_with_no_deliverable_reports_no_landing() {
        let git = landing_git(Scenario {
            nothing_to_land: true,
            ..Scenario::default()
        });

        let result = git.finalize(&git.reviewed(TaskVerdict::Complete, vec![])).await;

        assert!(result.success);
        assert_eq!(result.events[0].payload["landed"], false);
        assert_eq!(
            result.events[0].payload["summary"],
            "task completed, reviewed, and required no landing"
        );
        assert_eq!(git.refs().main, TRUNK);
        assert_eq!(git.count("merge --ff-only foundry-task/work"), 0);
        assert!(!git.worktree.present(), "no-op worktree should still be removed");
    }

    #[tokio::test]
    async fn complete_task_that_cannot_land_is_preserved_and_reported_truthfully() {
        let git = landing_git(Scenario {
            checkout_status: "?? unrelated.txt\n",
            ..Scenario::default()
        });

        let result = git.finalize(&git.reviewed(TaskVerdict::Complete, vec![])).await;

        assert!(!result.success);
        let payload = &result.events[0].payload;
        assert_eq!(
            payload["summary"],
            "complete work preserved but could not land on trunk (checkout_not_ready): \
             registered checkout is dirty; preserved task branch instead of risking user work"
        );
        assert_eq!(payload["land_blocked"], "checkout_not_ready");
        git.assert_preserved_as_reviewed(payload);
        assert!(
            !git.worktree.present(),
            "failed landing should still remove the disposable worktree"
        );
        assert_eq!(git.refs().main, TRUNK);
    }

    // --- trunk moved during the run -------------------------------------

    /// Trunk unchanged: the payload carries no rebase evidence at all, so the
    /// wire shape and summary are exactly what they were.
    #[tokio::test]
    async fn unchanged_trunk_lands_exactly_as_before() {
        let git = landing_git(Scenario::shared_trunk(&[]));

        let payload = git.finalize_complete().await;

        assert_eq!(payload["landed"], true);
        assert_eq!(payload["summary"], "task completed, reviewed, and landed");
        assert_eq!(payload["preservation_ref"], TASK);
        assert!(payload.get("land_blocked").is_none());
        assert!(payload.get("trunk_arrivals").is_none());
        assert_eq!(git.gate_runs(), 0, "gates must not be re-run when trunk did not move");
        assert_eq!(git.refs().origin_main, TASK);
        git.assert_order(&[
            "pull --ff-only origin main",
            "merge --ff-only foundry-task/work",
            "push origin main",
        ]);
    }

    /// The ops-01 incident of 2026-10-25: the registered checkout's pre-push
    /// hook wrote a whole validation run to git's stderr and the push failed.
    /// The run's summary is stored in its event and read by campaign
    /// formation, so it carries git's final lines, not the hook's flood.
    #[tokio::test]
    async fn a_push_failure_behind_a_noisy_hook_keeps_the_summary_bounded() {
        let hook = "validate: test output line that a hook prints for every case it runs\n";
        let git = landing_git(Scenario {
            push_refused: Some(format!(
                "{}client_loop: send disconnect: Broken pipe\n\
                 error: failed to push some refs to 'file:///remote.git'\n",
                hook.repeat(6000)
            )),
            ..Scenario::shared_trunk(&[])
        });

        let payload = git.finalize_complete().await;

        assert_eq!(payload["landed"], false);
        assert_eq!(payload["land_blocked"], "git_failed");
        let summary = payload["summary"].as_str().unwrap();
        assert!(summary.contains("git push origin main failed"), "{summary}");
        assert!(summary.contains("client_loop: send disconnect: Broken pipe"), "{summary}");
        assert!(summary.contains("failed to push some refs"), "{summary}");
        assert!(summary.contains("bytes omitted"), "{summary}");
        assert!(
            summary.len() < crate::workspace::GIT_FAILURE_DETAIL_BYTES + 512,
            "{} bytes",
            summary.len()
        );
    }

    /// The ops-01 incident: two documentation commits reached trunk while a
    /// reviewed-complete task ran. The task is rebased, re-verified and landed.
    #[tokio::test]
    async fn non_conflicting_trunk_movement_is_rebased_reverified_and_landed() {
        let git = landing_git(Scenario::shared_trunk(&[&[NOTES, ("trunk2", "docs: add guide")]]));

        let payload = git.finalize_complete().await;

        assert_eq!(payload["landed"], true);
        assert_eq!(payload["verdict"], "complete");
        assert!(payload.get("land_blocked").is_none());
        assert_eq!(
            payload["summary"],
            "task completed, reviewed, and landed after rebasing onto 2 trunk commit(s) that \
             arrived during the run"
        );
        assert_eq!(
            payload["trunk_arrivals"],
            serde_json::json!([
                {"commit": "trunk1", "subject": "docs: add notes"},
                {"commit": "trunk2", "subject": "docs: add guide"},
            ])
        );
        assert_eq!(git.gate_runs(), 1, "required gate re-ran once");
        let refs = git.refs();
        assert_eq!(refs.main, "task0+rebased", "the rebased commit is what landed");
        assert_eq!(payload["preservation_ref"], refs.main);
        assert_eq!(refs.origin_main, refs.main);
        assert_eq!(refs.origin_task, None, "landing pushes trunk, never the task branch");
        assert!(!git.worktree.present());
    }

    /// A conflicting trunk commit cannot be reconciled mechanically: the work
    /// is preserved as reviewed, and the verdict stays `complete`.
    #[tokio::test]
    async fn conflicting_trunk_movement_preserves_complete_work_with_a_typed_reason() {
        let git = landing_git(Scenario {
            rebase_conflicts: true,
            ..Scenario::shared_trunk(&[&[("trunk1", "edit readme")]])
        });

        let payload = git.finalize_complete().await;

        git.assert_preserved_as_reviewed(&payload);
        assert_eq!(payload["land_blocked"], "trunk_moved_conflict");
        assert!(
            payload["summary"].as_str().unwrap().starts_with(
                "complete work preserved but could not land on trunk (trunk_moved_conflict): \
                 trunk advanced during the run and rebasing onto it conflicted"
            ),
            "{}",
            payload["summary"]
        );
        assert_eq!(payload["trunk_arrivals"][0]["commit"], "trunk1");
        assert_eq!(git.gate_runs(), 0, "no gate runs on a rebase that conflicted");
        assert_eq!(git.refs().origin_main, "trunk1", "trunk must not move");
        git.assert_order(&[
            "rebase main",
            "rebase --abort",
            "reset --hard task0",
            "push -u origin foundry-task/work",
        ]);
    }

    /// The production mojentic-sw case: the run started from a continuation
    /// base that already lacked trunk, and nothing reached trunk while it ran.
    /// That is a stale start, not a race, and the reason must say so.
    #[tokio::test]
    async fn a_run_that_started_behind_trunk_reports_a_stale_base_not_a_moved_trunk() {
        let git = landing_git(Scenario {
            rebase_conflicts: true,
            ..Scenario::shared_trunk(&[&[NOTES]])
        });

        let payload = git.finalize_complete_from(Some(&stale_start())).await;

        git.assert_preserved_as_reviewed(&payload);
        assert_eq!(payload["land_blocked"], "stale_base_conflict");
        let summary = payload["summary"].as_str().unwrap();
        assert!(
            summary.starts_with(
                "complete work preserved but could not land on trunk (stale_base_conflict): \
                 the run started 1 commit(s) behind trunk and rebasing onto trunk conflicted"
            ),
            "{summary}"
        );
        assert!(!summary.contains("during the run"), "{summary}");
    }

    /// A clean rebase after a stale start lands, and the summary does not
    /// call the commits it lacked arrivals during the run.
    #[tokio::test]
    async fn a_stale_start_whose_rebase_is_clean_lands_without_claiming_trunk_moved() {
        let git = landing_git(Scenario::shared_trunk(&[&[NOTES]]));

        let payload = git.finalize_complete_from(Some(&stale_start())).await;

        assert_eq!(payload["landed"], true, "{payload}");
        assert_eq!(
            payload["summary"],
            "task completed, reviewed, and landed after rebasing onto 1 trunk commit(s) that \
             the run's starting base lacked"
        );
    }

    /// A run that recorded no start (it began before Foundry recorded one)
    /// keeps the stable tag, but its detail does not assert a race it cannot
    /// know about.
    #[tokio::test]
    async fn a_run_with_no_recorded_start_does_not_claim_trunk_moved_during_it() {
        let git = landing_git(Scenario {
            rebase_conflicts: true,
            ..Scenario::shared_trunk(&[&[NOTES]])
        });

        let payload = git.finalize_complete_from(None).await;

        assert_eq!(payload["land_blocked"], "trunk_moved_conflict");
        let summary = payload["summary"].as_str().unwrap();
        assert!(summary.contains("whether trunk moved during the run is unknown"), "{summary}");
        assert!(!summary.contains("trunk advanced during the run"), "{summary}");
    }

    /// A clean rebase is not enough: a required gate that goes red on the
    /// rebased tree keeps the work off trunk.
    #[tokio::test]
    async fn a_required_gate_failing_after_rebase_preserves_the_work() {
        let git = landing_git(Scenario {
            gate_fails: true,
            ..Scenario::shared_trunk(&[&[("trunk1", "add breaking file")]])
        });

        let payload = git.finalize_complete().await;

        git.assert_preserved_as_reviewed(&payload);
        assert_eq!(payload["land_blocked"], "trunk_moved_gates_failed");
        assert!(
            payload["summary"].as_str().unwrap().contains("rebased"),
            "{}",
            payload["summary"]
        );
        assert_eq!(payload["trunk_arrivals"][0]["commit"], "trunk1");
        assert_eq!(git.refs().origin_main, "trunk1", "trunk must not move");
        git.assert_order(&[
            "rebase main",
            "reset --hard task0",
            "push -u origin foundry-task/work",
        ]);
    }

    /// Trunk moved again while the gates re-ran: one more fetch, rebase and
    /// re-verify, then land.
    #[tokio::test]
    async fn trunk_moving_again_during_the_gate_rerun_gets_one_more_attempt() {
        let git = landing_git(Scenario::shared_trunk(&[&[NOTES], &[("trunk2", "again")]]));

        let payload = git.finalize_complete().await;

        assert_eq!(payload["landed"], true, "{payload}");
        assert_eq!(payload["trunk_arrivals"].as_array().unwrap().len(), 2);
        assert_eq!(payload["trunk_arrivals"][1]["subject"], "again");
        assert_eq!(git.gate_runs(), 2, "each rebased tree is verified");
        assert_eq!(git.refs().origin_main, "task0+rebased+rebased");
    }

    /// The retry is bounded: a trunk that keeps moving is not chased forever.
    #[tokio::test]
    async fn a_trunk_that_keeps_moving_is_preserved_after_two_rebases() {
        let git = landing_git(Scenario::shared_trunk(&[
            &[NOTES],
            &[("trunk2", "moving")],
            &[("trunk3", "moving")],
            &[("trunk4", "moving")],
        ]));

        let payload = git.finalize_complete().await;

        git.assert_preserved_as_reviewed(&payload);
        assert_eq!(payload["land_blocked"], "trunk_moved_repeatedly");
        assert_eq!(git.count("rebase main"), super::MAX_REBASES);
        // The first arrival, then one per gate re-run.
        assert_eq!(payload["trunk_arrivals"].as_array().unwrap().len(), 3);
        assert_eq!(git.count("push origin main"), 0);
    }

    // --- proof evidence, scratch and .foundry leftovers -----------------------

    /// A task's proof is read from its scratch directory outside the
    /// repository, and that directory is the proof evidence, as it stands.
    /// An edit to a tracked `.foundry` file does not land; it is restored, so
    /// that the worktree can be removed. (What reaches the commit is
    /// `stage_all_but_foundry_dir`'s decision, tested in `workspace`.)
    #[tokio::test]
    async fn the_scratch_directory_is_the_proof_evidence_and_dot_foundry_edits_stay_off_trunk() {
        let git = landing_git(Scenario {
            uncommitted: "M  .foundry/project.json\n?? docs/\n",
            edited: ".foundry/project.json\0",
            ..Scenario::default()
        });
        let scratch = crate::scratch::allocate(&git.dir.path().join("evidence"), "trace").unwrap();
        foundry_sdk::files::write(scratch.join("logs/red.log"), "rejection").unwrap();
        foundry_sdk::files::write(scratch.join("logs/green.log"), "correction").unwrap();
        let proof = serde_json::json!({"kind":"behavioral","source_change":"README.md",
            "rejecting":{"command":"probe","exit_code":1,"log":scratch.join("logs/red.log")},
            "corrected":{"command":"probe","exit_code":0,"log":scratch.join("logs/green.log")}});
        foundry_sdk::files::write(scratch.join("proof.json"), proof.to_string()).unwrap();

        let event = git.reviewed(TaskVerdict::Complete, vec![required_gate(true)]);
        let result = git.finalize(&with_scratch(event, &scratch)).await;
        let payload = &result.events[0].payload;

        assert_eq!(payload["landed"], true, "{payload}");
        assert_eq!(git.refs().main, COMMITTED);
        git.assert_order(&[
            "reset -q HEAD -- .foundry",
            "commit -m feat(p): automated task",
            "--literal-pathspecs checkout HEAD -- .foundry/project.json",
        ]);
        assert!(!git.worktree.present(), "a restored .foundry file must not prevent cleanup");
        assert_eq!(payload["proof_evidence"], scratch.to_string_lossy().as_ref());
        assert_eq!(
            foundry_sdk::files::read_to_string(scratch.join("proof.json")).unwrap(),
            proof.to_string(),
            "the proof is kept exactly as the executor wrote it"
        );
        assert_eq!(
            foundry_sdk::files::read_to_string(scratch.join("logs/red.log")).unwrap(),
            "rejection"
        );
        assert!(payload.get("uncommitted_artifacts").is_none(), "{payload}");
    }

    /// Files an agent still writes under `.foundry/` in the worktree are
    /// neither the task's work nor its evidence: finalize clears them, landed
    /// or preserved, so they do not keep the worktree from being removed.
    #[tokio::test]
    async fn new_dot_foundry_files_stay_off_trunk_and_do_not_block_cleanup() {
        for (verdict, landed) in [(TaskVerdict::Complete, true), (defect(), false)] {
            let git = landing_git(Scenario {
                uncommitted: "?? .foundry/\n?? docs/\n",
                stray: ".foundry/logs/1.stdout.log\0",
                ..Scenario::default()
            });

            let result = git.finalize(&git.reviewed(verdict, vec![required_gate(true)])).await;

            let payload = &result.events[0].payload;
            assert_eq!(payload["landed"], landed, "{payload}");
            assert_eq!(payload["preservation_ref"], if landed { COMMITTED } else { BRANCH });
            assert_eq!(git.refs().main, if landed { COMMITTED } else { TRUNK });
            git.assert_order(&[
                "reset -q HEAD -- .foundry",
                "commit -m feat(p): automated task",
                "clean -fdx -- .foundry",
            ]);
            assert!(!git.worktree.present(), "landed: {landed}");
        }
    }

    /// A run whose scratch holds no proof names no proof evidence.
    #[tokio::test]
    async fn a_run_without_proof_names_no_proof_evidence() {
        let git = landing_git(Scenario::default());
        let scratch = crate::scratch::allocate(&git.dir.path().join("evidence"), "trace").unwrap();

        let event = git.reviewed(TaskVerdict::Complete, vec![required_gate(true)]);
        let result = git.finalize(&with_scratch(event, &scratch)).await;
        let payload = &result.events[0].payload;

        assert_eq!(payload["landed"], true, "{payload}");
        assert!(payload.get("proof_evidence").is_none(), "{payload}");
    }

    /// The 2026-11 ops-01 incident: build output that agents left in scratch
    /// (a coverage target directory, an integration checkout's `deps` and
    /// `_build`) put 37G into the evidence store. Finalize trims it from the
    /// scratch directory and records what it removed; the evidence beside it
    /// stays.
    #[tokio::test]
    async fn finalize_trims_build_output_from_the_scratch_directory() {
        let git = landing_git(Scenario::default());
        let scratch = crate::scratch::allocate(&git.dir.path().join("evidence"), "trace").unwrap();
        foundry_sdk::files::write(scratch.join("logs/1.stdout.log"), "cargo test").unwrap();
        let coverage = scratch.join("coverage-target/debug/deps");
        foundry_sdk::files::create_dir_all(&coverage).unwrap();
        foundry_sdk::files::write(coverage.join("foundryd-1a2b"), vec![0_u8; 4096]).unwrap();
        let build = scratch.join("integration/app/deps/jason/_build");
        foundry_sdk::files::create_dir_all(&build).unwrap();
        foundry_sdk::files::write(build.join("a.beam"), "beam").unwrap();
        foundry_sdk::files::write(scratch.join("integration/report.md"), "report").unwrap();

        let event = git.reviewed(TaskVerdict::Complete, vec![required_gate(true)]);
        let result = git.finalize(&with_scratch(event, &scratch)).await;

        assert_eq!(result.events[0].payload["landed"], true);
        assert!(!scratch.join("coverage-target").present());
        assert!(!scratch.join("integration/app/deps").present());
        assert_eq!(
            foundry_sdk::files::read_to_string(scratch.join("integration/report.md")).unwrap(),
            "report"
        );
        assert!(scratch.join("logs/1.stdout.log").is_present_file());
        let trimmed: serde_json::Value = serde_json::from_slice(
            &foundry_sdk::files::read(scratch.join("trimmed.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(trimmed["files"], 2, "{trimmed}");
        assert_eq!(trimmed["bytes"], 4100, "{trimmed}");
        assert_eq!(
            trimmed["directories"],
            serde_json::json!([
                {"path": "coverage-target", "files": 1, "bytes": 4096},
                {"path": "integration/app/deps", "files": 1, "bytes": 4},
            ])
        );
    }

    // --- git hooks inside push: the derived limit --------------------------

    /// When a slow hook runs relative to the refs its command moves.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Hook {
        /// Before them, as a pre-push hook does.
        Pre,
        /// After them, as a post-merge hook does.
        Post,
    }

    /// Stands in for a repository hook that makes one git command slow.
    ///
    /// A command starting with `command` waits `duration` under the timeout it
    /// was given, exactly as the real gateway bounds a child process, and
    /// fails with the real gateway's timeout error when the wait exceeds it.
    /// `git` answers the command itself, and every other one. Every matching
    /// command's timeout is recorded. Run under paused tokio time so the wait
    /// costs nothing.
    struct SlowHookShellGateway {
        git: Arc<FakeShellGateway>,
        command: &'static [&'static str],
        hook: Hook,
        duration: Duration,
        timeouts: Mutex<Vec<(String, Option<Duration>)>>,
    }

    impl SlowHookShellGateway {
        fn new(
            git: &LandingGit,
            (hook, command): (Hook, &'static [&'static str]),
            duration: Duration,
        ) -> Arc<Self> {
            Arc::new(Self {
                git: Arc::clone(&git.shell),
                command,
                hook,
                duration,
                timeouts: Mutex::new(Vec::new()),
            })
        }

        fn timeouts(&self) -> Vec<(String, Option<Duration>)> {
            self.timeouts.lock().unwrap().clone()
        }

        async fn run_hook(&self, args: &[&str], timeout: Option<Duration>) -> Result<()> {
            self.timeouts.lock().unwrap().push((args.join(" "), timeout));
            let limit = timeout.unwrap_or(crate::shell::DEFAULT_TIMEOUT);
            anyhow::Context::with_context(
                tokio::time::timeout(limit, tokio::time::sleep(self.duration)).await,
                || format!("command timed out after {:.1}s: git", limit.as_secs_f64()),
            )
        }
    }

    impl ShellGateway for SlowHookShellGateway {
        fn run<'a>(
            &'a self,
            working_dir: &'a Path,
            command: &'a str,
            args: &'a [&'a str],
            env: Option<&'a [(String, String)]>,
            timeout: Option<Duration>,
        ) -> Pin<Box<dyn std::future::Future<Output = Result<CommandResult>> + Send + 'a>> {
            Box::pin(async move {
                let slow = command == "git" && args.starts_with(self.command);
                if slow && self.hook == Hook::Pre {
                    self.run_hook(args, timeout).await?;
                }
                let result = self.git.run(working_dir, command, args, env, timeout).await?;
                if slow && self.hook == Hook::Post {
                    self.run_hook(args, timeout).await?;
                }
                Ok(result)
            })
        }
    }

    const LANDING_PUSH: (Hook, &[&str]) = (Hook::Pre, &["push", "origin", "main"]);
    const PRESERVATION_PUSH: (Hook, &[&str]) = (Hook::Pre, &["push", "-u", "origin"]);
    const LANDING_MERGE: (Hook, &[&str]) = (Hook::Post, &["merge", "--ff-only"]);

    /// Two required gates of 20 minutes each, and an optional one the hook
    /// limit must ignore, on the task branch only.
    fn hook_gates_on_task_branch(git: &LandingGit) {
        write_gates(
            &git.worktree,
            &serde_json::json!([
                {"name": "lint", "command": "true", "required": true, "timeout": 1200},
                {"name": "test", "command": "true", "required": true, "timeout": 1200},
                {"name": "e2e", "command": "true", "required": false, "timeout": 90000}
            ]),
        );
    }

    /// The limit those gates give.
    fn hook_gates_limit() -> Duration {
        Duration::from_mins(40)
            .mul_f64(crate::gate_runner::host_gate_timeout_scale())
            .min(crate::git_hook_timeout::GIT_HOOK_TIMEOUT_CEILING)
    }

    async fn finalize_slowly(
        git: &LandingGit,
        shell: &Arc<SlowHookShellGateway>,
        verdict: TaskVerdict,
    ) -> serde_json::Value {
        let event = git.reviewed(verdict, vec![required_gate(true)]);
        let result = git.finalize_through(shell.clone(), &event).await;
        result.events[0].payload.clone()
    }

    /// The ops-01 incident of 2026-10-26: a pre-push hook that ran the
    /// project's whole validation outlasted the shell's five-minute default,
    /// and landing-eligible work stayed off trunk. A push that takes longer
    /// than five minutes but less than the project's required gates allow
    /// now lands.
    #[tokio::test(start_paused = true)]
    async fn a_push_whose_hook_outlasts_the_shell_default_but_not_the_gates_lands() {
        let git = landing_git(Scenario::shared_trunk(&[]));
        hook_gates_on_task_branch(&git);
        let push = Duration::from_secs(301);
        assert!(push > crate::shell::DEFAULT_TIMEOUT && push < hook_gates_limit());
        let shell = SlowHookShellGateway::new(&git, LANDING_PUSH, push);

        let payload = finalize_slowly(&git, &shell, remainder("docs")).await;

        assert_eq!(payload["landed"], true, "{payload}");
        assert!(payload.get("land_blocked").is_none(), "{payload}");
        assert_eq!(git.refs().origin_main, TASK);
        assert_eq!(
            shell.timeouts(),
            [("push origin main".to_string(), Some(hook_gates_limit()))],
            "the landing push runs under the limit derived from the task's required gates"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_push_still_running_at_the_derived_limit_is_a_typed_blocked_landing() {
        let git = landing_git(Scenario::shared_trunk(&[]));
        hook_gates_on_task_branch(&git);
        let shell = SlowHookShellGateway::new(
            &git,
            LANDING_PUSH,
            hook_gates_limit() + Duration::from_secs(1),
        );

        let payload = finalize_slowly(&git, &shell, TaskVerdict::Complete).await;

        assert_eq!(payload["land_blocked"], "git_hook_timed_out");
        git.assert_preserved_as_reviewed(&payload);
        assert_checkout_rewound(&git);
        let summary = payload["summary"].as_str().unwrap();
        assert!(
            summary.starts_with(
                "complete work preserved but could not land on trunk (git_hook_timed_out): \
                 git push origin main was still running when it reached its"
            ),
            "{summary}"
        );
        assert!(summary.contains("git hook (pre-push, for a push) was most likely still running"));
        assert!(
            summary.contains(
                "The limit is the sum of the 2 required gate timeout(s) in .hone-gates.json"
            ),
            "{summary}"
        );
    }

    /// What git does when a post-merge hook outlasts the merge's limit: it
    /// moves the ref before running that hook, so the killed merge has
    /// already advanced the checkout.
    #[tokio::test(start_paused = true)]
    async fn a_merge_killed_in_its_post_merge_hook_rewinds_the_checkout() {
        let git = landing_git(Scenario::shared_trunk(&[]));
        let shell = SlowHookShellGateway::new(&git, LANDING_MERGE, Duration::from_hours(3));

        let payload = finalize_slowly(&git, &shell, TaskVerdict::Complete).await;

        assert_eq!(payload["land_blocked"], "git_hook_timed_out", "{payload}");
        git.assert_preserved_as_reviewed(&payload);
        assert_checkout_rewound(&git);
        assert_eq!(git.count("push origin main"), 0);
        let summary = payload["summary"].as_str().unwrap();
        assert!(summary.contains("git merge --ff-only"), "{summary}");
        assert!(!summary.contains("could not be reset"), "{summary}");
    }

    /// Trunk did not move, and the registered checkout's local base is back on
    /// the commit the merge found, put there by a reset that refuses to
    /// discard anything a hook wrote.
    fn assert_checkout_rewound(git: &LandingGit) {
        let refs = git.refs();
        assert_eq!(refs.origin_main, TRUNK, "trunk did not move");
        assert_eq!(
            refs.main, TRUNK,
            "the checkout's main is not left ahead of origin at the task head"
        );
        git.assert_order(&["merge --ff-only foundry-task/work", "reset --keep trunk0"]);
    }

    /// Origin refuses the landing push outright. The checkout's main goes back
    /// to origin's, so the next cycle neither diverges on pull nor counts the
    /// work as landed, and the work stays on its task branch.
    #[tokio::test]
    async fn a_rejected_landing_push_rewinds_the_checkout_and_keeps_its_reason() {
        let git = landing_git(Scenario {
            push_refused: Some(
                "remote: main is protected\n\
                 To file:///remote.git\n \
                 ! [remote rejected] main -> main (pre-receive hook declined)\n\
                 error: failed to push some refs to 'file:///remote.git'\n"
                    .to_string(),
            ),
            ..Scenario::shared_trunk(&[])
        });

        let payload = git.finalize_complete().await;

        assert_eq!(payload["land_blocked"], "git_failed");
        let summary = payload["summary"].as_str().unwrap();
        assert!(summary.contains("git push origin main failed"), "{summary}");
        assert!(summary.contains("main is protected"), "{summary}");
        assert!(!summary.contains("could not be reset"), "{summary}");
        assert_checkout_rewound(&git);
        git.assert_preserved_as_reviewed(&payload);
    }

    /// A pre-push hook edits a file the task changed and then fails the push.
    /// `reset --keep` refuses to discard that edit, so the checkout stays at
    /// the task head. The push's reason stands and the summary tells an
    /// operator what to repair.
    #[tokio::test]
    async fn a_rewind_that_fails_keeps_the_push_reason_and_reports_the_checkout() {
        let git = landing_git(Scenario {
            push_refused: Some(
                "pre-push rejected main\n\
                 error: failed to push some refs to 'file:///remote.git'\n"
                    .to_string(),
            ),
            rewind_refused: true,
            ..Scenario::shared_trunk(&[])
        });

        let payload = git.finalize_complete().await;

        assert_eq!(payload["landed"], false);
        assert_eq!(payload["land_blocked"], "git_failed", "the push's reason is kept");
        let summary = payload["summary"].as_str().unwrap();
        assert!(summary.contains("git push origin main failed"), "{summary}");
        assert!(summary.contains("pre-push rejected main"), "{summary}");
        assert!(
            summary.contains(
                "the registered checkout's 'main' was left at the task head, ahead of origin, \
                 and could not be reset to"
            ),
            "{summary}"
        );
        assert!(summary.contains("git reset --keep"), "{summary}");
        assert_eq!(git.refs().origin_main, TRUNK, "trunk did not move");
        assert_eq!(git.refs().main, TASK);
        assert!(
            git.sent()
                .iter()
                .all(|sent| !sent.starts_with("reset --hard") && !sent.starts_with("checkout")),
            "nothing may discard the hook's edit: {:#?}",
            git.sent()
        );
    }

    /// Preservation's push runs the same hook. Still running at its limit, it
    /// falls back to a bundle instead of failing the whole finalize.
    #[tokio::test(start_paused = true)]
    async fn a_preservation_push_still_running_at_its_limit_falls_back_to_a_bundle() {
        let git = landing_git(Scenario::shared_trunk(&[]));
        hook_gates_on_task_branch(&git);
        let shell = SlowHookShellGateway::new(
            &git,
            PRESERVATION_PUSH,
            hook_gates_limit() + Duration::from_secs(1),
        );

        let payload = finalize_slowly(&git, &shell, defect()).await;

        assert_eq!(payload["verdict"], "defect", "not a runner error: {payload}");
        assert_eq!(payload["diagnosis"], "not yet");
        let preserved = payload["preservation_ref"].as_str().unwrap();
        let bundle = preserved.strip_prefix("bundle:").expect("preserved as a bundle");
        assert_eq!(
            shell.timeouts(),
            [(format!("push -u origin {BRANCH}"), Some(hook_gates_limit()))]
        );
        assert!(Path::new(bundle).starts_with(&git.preserved), "{bundle}");
        assert!(Path::new(bundle).is_present_file());
        git.assert_order(&[&format!("bundle create {bundle} HEAD {BRANCH}")]);
    }

    // --- real Git: what only Git can show ----------------------------------

    /// A shared repository whose trunk another session can push to while the
    /// task runs: `origin`, the registered checkout, a second clone standing
    /// in for the other session, and a task worktree carrying one commit.
    struct SharedTrunk {
        checkout: PathBuf,
        worktree: PathBuf,
        other: PathBuf,
        remote: PathBuf,
        gate_log: PathBuf,
        /// The task branch's commit.
        task_head: String,
        /// What workspace preparation recorded: the task started on trunk.
        start: WorkspaceBase,
        _dir: tempfile::TempDir,
    }

    /// The required gate passes unless the tree holds `BREAKS.md`, and
    /// records each run beside the repositories.
    fn shared_trunk() -> SharedTrunk {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let remote = dir.join("remote.git");
        let remote_url = format!("file://{}", remote.display());
        let (checkout, worktree, other) =
            (dir.join("checkout"), dir.join("worktree"), dir.join("other"));
        let gate_log = dir.join("gate-log");
        git(dir, &["init", "--bare", "-b", "main", remote.to_str().unwrap()]);
        git(dir, &["init", "-b", "main", checkout.to_str().unwrap()]);
        git(&checkout, &["config", "user.email", "foundry-test@example.com"]);
        git(&checkout, &["config", "user.name", "Foundry Test"]);
        foundry_sdk::files::write(checkout.join("README.md"), "base\n").unwrap();
        let gate = format!("test ! -f BREAKS.md && echo ran >> {}", gate_log.display());
        write_gates(
            &checkout,
            &serde_json::json!([{"name": "rebased", "command": gate, "required": true}]),
        );
        git(&checkout, &["add", "README.md", ".hone-gates.json"]);
        git(&checkout, &["commit", "-m", "initial"]);
        git(&checkout, &["remote", "add", "origin", &remote_url]);
        git(&checkout, &["push", "-u", "origin", "main"]);
        git(dir, &["clone", "-b", "main", &remote_url, other.to_str().unwrap()]);
        git(&other, &["config", "user.email", "other-session@example.com"]);
        git(&other, &["config", "user.name", "Other Session"]);
        let started_on = git(&checkout, &["rev-parse", "HEAD"]);
        git(
            &checkout,
            &[
                "worktree",
                "add",
                "-b",
                BRANCH,
                worktree.to_str().unwrap(),
                "main",
            ],
        );
        foundry_sdk::files::write(worktree.join("README.md"), "base\ntask change\n").unwrap();
        git(&worktree, &["add", "README.md"]);
        git(&worktree, &["commit", "-m", "task change"]);
        SharedTrunk {
            task_head: git(&worktree, &["rev-parse", "HEAD"]),
            checkout,
            worktree,
            other,
            remote,
            gate_log,
            start: WorkspaceBase {
                commit: started_on.clone(),
                trunk: started_on,
            },
            _dir: root,
        }
    }

    impl SharedTrunk {
        /// Another session pushes a commit to trunk.
        fn advance(&self, file: &str, contents: &str, message: &str) -> String {
            foundry_sdk::files::write(self.other.join(file), contents).unwrap();
            git(&self.other, &["add", file]);
            git(&self.other, &["commit", "-m", message]);
            git(&self.other, &["push", "origin", "main"]);
            git(&self.other, &["rev-parse", "HEAD"])
        }

        /// The commit origin's `branch` is on; empty when origin has none.
        fn on_origin(&self, branch: &str) -> String {
            git(&self.checkout, &["ls-remote", "origin", &format!("refs/heads/{branch}")])
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_string()
        }

        async fn finalize(&self, verdict: TaskVerdict) -> serde_json::Value {
            let event = reviewed(&self.worktree, BRANCH, verdict, vec![required_gate(true)]);
            let registry = registry_with_entry(entry(&self.checkout, true));
            FinalizeTask::with_gateways(registry, Arc::new(CleanProcessShellGateway))
                .with_preserved(self.checkout.with_file_name("preserved"))
                .execute(&started_on(event, &self.start))
                .await
                .unwrap()
                .events[0]
                .payload
                .clone()
        }

        /// The task's reviewed commit is preserved on its branch, here and on
        /// origin.
        fn assert_reviewed_branch_preserved(&self, payload: &serde_json::Value) {
            assert_eq!(payload["landed"], false, "{payload}");
            assert_eq!(payload["verdict"], "complete");
            assert_eq!(payload["preservation_ref"], BRANCH);
            assert_eq!(git(&self.checkout, &["rev-parse", BRANCH]), self.task_head);
            assert_eq!(self.on_origin(BRANCH), self.task_head);
        }
    }

    #[tokio::test]
    #[ignore = "integration: real git"]
    async fn real_git_lands_by_fast_forward_and_after_a_rebase() {
        let unmoved = shared_trunk();
        let payload = unmoved.finalize(TaskVerdict::Complete).await;
        assert_eq!(payload["landed"], true, "{payload}");
        assert_eq!(payload["preservation_ref"], unmoved.task_head);
        assert_eq!(unmoved.on_origin("main"), unmoved.task_head);
        assert!(!unmoved.gate_log.present(), "trunk did not move, so no gate re-ran");
        assert!(!unmoved.worktree.present());

        let moved = shared_trunk();
        let first = moved.advance("NOTES.md", "notes\n", "docs: add notes");
        let second = moved.advance("GUIDE.md", "guide\n", "docs: add guide");
        let payload = moved.finalize(TaskVerdict::Complete).await;
        assert_eq!(payload["landed"], true, "{payload}");
        assert_eq!(
            payload["trunk_arrivals"],
            serde_json::json!([
                {"commit": first, "subject": "docs: add notes"},
                {"commit": second, "subject": "docs: add guide"},
            ])
        );
        assert_eq!(foundry_sdk::files::read_to_string(&moved.gate_log).unwrap(), "ran\n");
        let trunk = git(&moved.checkout, &["rev-parse", "HEAD"]);
        assert_eq!(payload["preservation_ref"], trunk);
        assert_eq!(moved.on_origin("main"), trunk);
        assert_eq!(git(&moved.checkout, &["rev-parse", "HEAD^"]), second);
        assert_eq!(git(&moved.checkout, &["show", "HEAD:README.md"]), "base\ntask change");
        assert!(!moved.worktree.present());
        assert_eq!(moved.on_origin(BRANCH), "", "landing never pushes the task branch");
    }

    /// The reviewed commit survives a rebase that conflicts, one that a stale
    /// start explains, and one whose gates then fail.
    #[tokio::test]
    #[ignore = "integration: real git"]
    async fn real_git_restores_the_reviewed_branch_when_a_rebase_cannot_land() {
        for (file, stale, reason) in [
            ("README.md", false, "trunk_moved_conflict"),
            ("README.md", true, "stale_base_conflict"),
            ("BREAKS.md", false, "trunk_moved_gates_failed"),
        ] {
            let mut shared = shared_trunk();
            let arrived = shared.advance(file, "base\ntrunk change\n", "trunk moved");
            if stale {
                shared.start.trunk.clone_from(&arrived);
            }

            let payload = shared.finalize(TaskVerdict::Complete).await;

            assert_eq!(payload["land_blocked"], reason, "{payload}");
            shared.assert_reviewed_branch_preserved(&payload);
            assert_eq!(shared.on_origin("main"), arrived, "trunk must not move");
            assert!(!shared.worktree.present());
        }
    }

    /// Origin's refusal rewinds the checkout; an edit a pre-push hook left in
    /// a file the task changed makes `reset --keep` refuse, and survives.
    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "integration: real git and hooks"]
    async fn real_git_rejected_push_rewinds_unless_a_hook_edit_would_be_lost() {
        use foundry_sdk::test_support::write_executable;

        let refused = shared_trunk();
        write_executable(
            &refused.remote.join("hooks/pre-receive"),
            "#!/bin/sh\n\
             while read old new ref; do\n\
               if [ \"$ref\" = refs/heads/main ]; then echo 'main is protected' >&2; exit 1; fi\n\
             done\n",
        )
        .unwrap();
        let payload = refused.finalize(TaskVerdict::Complete).await;
        assert_eq!(payload["land_blocked"], "git_failed");
        assert!(payload["summary"].as_str().unwrap().contains("main is protected"), "{payload}");
        refused.assert_reviewed_branch_preserved(&payload);
        assert_eq!(refused.on_origin("main"), refused.start.trunk);
        assert_eq!(git(&refused.checkout, &["rev-parse", "main"]), refused.start.trunk);
        assert_eq!(git(&refused.checkout, &["branch", "--show-current"]), "main");
        assert_eq!(git(&refused.checkout, &["status", "--porcelain"]), "");

        let scribbled = shared_trunk();
        write_executable(
            &scribbled.checkout.join(".git/hooks/pre-push"),
            "#!/bin/sh\n\
             while read local_ref local_sha remote_ref remote_sha; do\n\
               if [ \"$remote_ref\" = refs/heads/main ]; then\n\
                 echo 'hook scribble' >> README.md\n\
                 exit 1\n\
               fi\n\
             done\n",
        )
        .unwrap();
        let payload = scribbled.finalize(TaskVerdict::Complete).await;
        assert_eq!(payload["land_blocked"], "git_failed");
        assert!(payload["summary"].as_str().unwrap().contains("could not be reset to"));
        assert_eq!(scribbled.on_origin("main"), scribbled.start.trunk);
        assert_eq!(git(&scribbled.checkout, &["rev-parse", "main"]), scribbled.task_head);
        assert!(
            foundry_sdk::files::read_to_string(scribbled.checkout.join("README.md"))
                .unwrap()
                .contains("hook scribble"),
            "the hook's edit was not discarded"
        );
    }

    /// One state an agent can leave `.foundry` in, and what Git lands of it.
    struct FoundryDirCase {
        name: &'static str,
        /// Files HEAD tracks before the agent runs.
        tracked: &'static [(&'static str, &'static str)],
        /// A `.gitignore` HEAD tracks before the agent runs.
        ignored: Option<&'static str>,
        agent: fn(&Path),
        /// The task commit's changes beside `docs/notes.md`.
        lands: &'static [&'static str],
        /// The `.foundry` files on the branch afterwards, with their content.
        keeps: &'static [(&'static str, &'static str)],
    }

    fn put(tree: &Path, file: &str, contents: &str) {
        let path = tree.join(file);
        foundry_sdk::files::create_dir_all(path.parent().unwrap()).unwrap();
        foundry_sdk::files::write(path, contents).unwrap();
    }

    fn delete(tree: &Path, file: &str) {
        foundry_sdk::files::remove_file(tree.join(file)).unwrap();
    }

    const FOUNDRY_DIR_CASES: &[FoundryDirCase] = &[
        FoundryDirCase {
            name: "new files",
            tracked: &[],
            ignored: None,
            agent: |tree| put(tree, ".foundry/logs/1.stdout.log", "output"),
            lands: &[],
            keeps: &[],
        },
        FoundryDirCase {
            name: "a tracked file edited and staged",
            tracked: &[(".foundry/x.json", "head")],
            ignored: None,
            agent: |tree| {
                put(tree, ".foundry/x.json", "agent");
                git(tree, &["add", ".foundry"]);
            },
            lands: &[],
            keeps: &[(".foundry/x.json", "head")],
        },
        FoundryDirCase {
            name: "a tracked file deleted with git rm",
            tracked: &[
                (".foundry/old.json", "legacy"),
                (".foundry/kept.json", "kept"),
            ],
            ignored: None,
            agent: |tree| {
                git(tree, &["rm", "--quiet", ".foundry/old.json"]);
            },
            lands: &["D\t.foundry/old.json"],
            keeps: &[(".foundry/kept.json", "kept")],
        },
        FoundryDirCase {
            name: "tracked proof scratch",
            tracked: &[
                (".foundry/proof.json", "{}"),
                (".foundry/logs/old.log", "old"),
            ],
            ignored: None,
            agent: |tree| {
                put(tree, ".foundry/proof.json", "{\"kind\":\"direct\"}");
                delete(tree, ".foundry/logs/old.log");
                put(tree, ".foundry/logs/new.log", "new");
            },
            lands: &["D\t.foundry/logs/old.log"],
            keeps: &[(".foundry/proof.json", "{}")],
        },
        FoundryDirCase {
            name: "files a new .gitignore ignores",
            tracked: &[],
            ignored: None,
            agent: |tree| {
                put(tree, ".gitignore", ".foundry/runtime/\n");
                put(tree, ".foundry/runtime/nested/session.log", "runtime state");
            },
            lands: &["A\t.gitignore"],
            keeps: &[],
        },
        // The 2026-10-11 Bedrock incident: a `.foundry` exclude pathspec makes
        // git exit 1 ("paths are ignored") once the repository ignores it.
        FoundryDirCase {
            name: ".foundry ignored whole",
            tracked: &[],
            ignored: Some(".foundry/\n"),
            agent: |tree| put(tree, ".foundry/armature/result.json", "{}"),
            lands: &[],
            keeps: &[],
        },
        FoundryDirCase {
            name: ".foundry ignored but partly tracked",
            tracked: &[
                (".foundry/old.json", "legacy"),
                (".foundry/kept.json", "kept"),
            ],
            ignored: Some(".foundry/\n"),
            agent: |tree| {
                delete(tree, ".foundry/old.json");
                put(tree, ".foundry/kept.json", "agent");
                put(tree, ".foundry/forced.json", "forced");
                git(tree, &["add", "--force", ".foundry/forced.json"]);
            },
            lands: &["D\t.foundry/old.json"],
            keeps: &[(".foundry/kept.json", "kept")],
        },
        FoundryDirCase {
            name: "a tracked file replaced by a directory",
            tracked: &[(".foundry/state", "file")],
            ignored: None,
            agent: |tree| {
                delete(tree, ".foundry/state");
                put(tree, ".foundry/state/inner.json", "inner");
            },
            lands: &["D\t.foundry/state"],
            keeps: &[],
        },
    ];

    /// The commands [`crate::workspace`] sends land a project change and only
    /// deletions of tracked files under `.foundry`, on trunk or on the
    /// preserved branch, and leave a worktree Git will remove.
    #[tokio::test]
    #[ignore = "integration: real git"]
    async fn real_git_lands_only_deletions_from_dot_foundry() {
        for case in FOUNDRY_DIR_CASES {
            for (verdict, revision) in [(TaskVerdict::Complete, "main"), (defect(), BRANCH)] {
                let shared = shared_trunk();
                for (file, contents) in case.tracked {
                    put(&shared.worktree, file, contents);
                    git(&shared.worktree, &["add", file]);
                }
                if let Some(ignored) = case.ignored {
                    put(&shared.worktree, ".gitignore", ignored);
                    git(&shared.worktree, &["add", ".gitignore"]);
                }
                git(&shared.worktree, &["commit", "--allow-empty", "-m", "before the agent"]);
                (case.agent)(&shared.worktree);
                put(&shared.worktree, "docs/notes.md", "kept\n");

                let payload = shared.finalize(verdict).await;

                let context = format!("{} on {revision}: {payload}", case.name);
                assert_eq!(payload["landed"], revision == "main", "{context}");
                assert_eq!(
                    git(&shared.checkout, &["show", "--name-status", "--format=", revision])
                        .lines()
                        .collect::<Vec<_>>(),
                    [case.lands, &["A\tdocs/notes.md"]].concat(),
                    "{context}"
                );
                let kept: Vec<String> = git(
                    &shared.checkout,
                    &["ls-tree", "-r", "--name-only", revision, "--", ".foundry"],
                )
                .lines()
                .map(str::to_string)
                .collect();
                assert_eq!(
                    kept,
                    case.keeps.iter().map(|(file, _)| *file).collect::<Vec<_>>(),
                    "{context}"
                );
                for (file, contents) in case.keeps {
                    assert_eq!(
                        git(&shared.checkout, &["show", &format!("{revision}:{file}")]),
                        *contents,
                        "{context}"
                    );
                }
                assert!(!shared.worktree.present(), "{context}");
            }
        }
    }

    /// With origin gone, the bundle holds the task branch and a `HEAD` that a
    /// clone or a bare fetch can resolve.
    #[tokio::test]
    #[ignore = "integration: real git"]
    async fn real_git_bundles_work_it_cannot_push() {
        let shared = shared_trunk();
        foundry_sdk::files::remove_dir_all(&shared.remote).unwrap();

        let payload = shared.finalize(defect()).await;

        let preserved = payload["preservation_ref"].as_str().unwrap();
        let bundle = preserved.strip_prefix("bundle:").expect("preserved as a bundle");
        let heads = git(&shared.checkout, &["bundle", "list-heads", bundle]);
        assert!(heads.contains(&format!("{} refs/heads/{BRANCH}", shared.task_head)), "{heads}");
        assert!(heads.contains(&format!("{} HEAD", shared.task_head)), "{heads}");
        assert!(!shared.worktree.present());
    }
}
