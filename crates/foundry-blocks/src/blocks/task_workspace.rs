use foundry_sdk::files::FileProbe as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use foundry_sdk::payload::WorkspaceBase;
use foundry_sdk::registry::ProjectEntry;

use crate::gateway::ShellGateway;
use crate::workspace::{checked, git_failure_detail, task_workspace_paths};

pub(crate) struct TaskWorkspace {
    pub path: PathBuf,
    pub branch: String,
    /// Where the workspace started and the trunk observed while preparing it.
    pub base: WorkspaceBase,
}

/// A continuation refused before any agent session: the preserved work it was
/// to continue is behind trunk, and replaying it onto trunk conflicts.
///
/// An agent cannot repair this. It may not rewrite history, so finalize would
/// replay the same preserved commits onto trunk and hit the same conflict after
/// the whole session had been spent. Preparation refuses instead and names the
/// files, so whoever dispatched the continuation can choose what to do with the
/// preserved work, which stays untouched at its ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ContinuationConflict {
    /// The continuation ref as dispatched: a branch, a commit, or `bundle:<path>`.
    pub base_ref: String,
    /// The preserved commit that ref resolved to.
    pub preserved: String,
    /// The trunk commit observed while preparing.
    pub trunk: String,
    /// Trunk commits the preserved work's base lacked.
    pub behind: u64,
    /// Paths left conflicted where the rebase stopped (the first preserved
    /// commit that conflicted), in Git's order.
    pub files: Vec<String>,
}

impl std::fmt::Display for ContinuationConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "continuation refused before any agent session: the preserved work at {} ({}) is \
             {} commit(s) behind trunk ({}) and replaying it onto trunk conflicts in: {}. \
             The preserved ref is untouched; carry the work forward by reapplying it onto trunk",
            self.base_ref,
            self.preserved,
            self.behind,
            self.trunk,
            self.files.join(", ")
        )
    }
}

impl std::error::Error for ContinuationConflict {}

async fn ref_exists_locally(shell: &dyn ShellGateway, cwd: &Path, reference: &str) -> Result<bool> {
    let result = shell
        .run(cwd, "git", &["rev-parse", "--verify", "--quiet", reference], None, None)
        .await?;
    Ok(result.success)
}

/// The exact commit `reference` names, so a later fetch that rewrites
/// `FETCH_HEAD` cannot change what preparation acts on.
async fn commit_of(shell: &dyn ShellGateway, cwd: &Path, reference: &str) -> Result<String> {
    checked(shell, cwd, &["rev-parse", "--verify", &format!("{reference}^{{commit}}")]).await
}

/// Whether `ancestor` is reachable from `descendant`.
async fn is_ancestor(
    shell: &dyn ShellGateway,
    cwd: &Path,
    ancestor: &str,
    descendant: &str,
) -> Result<bool> {
    let result = shell
        .run(cwd, "git", &["merge-base", "--is-ancestor", ancestor, descendant], None, None)
        .await?;
    match result.exit_code {
        0 => Ok(true),
        1 => Ok(false),
        code => bail!(
            "git merge-base --is-ancestor failed ({code}): {}",
            git_failure_detail(&result.stderr)
        ),
    }
}

/// The branch ref a preservation bundle carries.
///
/// Resume reads the ref out of the artifact rather than relying on the bundle's
/// `HEAD`, so it does not depend on how the bundle was written. Bundles created
/// before `preserve` recorded `HEAD` hold only `refs/heads/<task branch>`, and a
/// bare `git fetch <bundle>` against one dies with "couldn't find remote ref
/// HEAD" — reading the ref keeps the work already sitting in `~/.foundry/preserved`
/// recoverable.
async fn bundle_branch_ref(shell: &dyn ShellGateway, repo: &Path, bundle: &str) -> Result<String> {
    let heads = checked(shell, repo, &["bundle", "list-heads", bundle]).await?;
    heads
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
        .find(|name| name.starts_with("refs/heads/"))
        .map(str::to_string)
        .with_context(|| format!("preservation bundle carries no branch ref: {bundle}"))
}

/// The commit a continuation ref (local branch or commit, remote ref, or
/// `bundle:<path>`) resolves to, fetching it into the object store when it is
/// not local.
async fn continuation_commit(
    shell: &dyn ShellGateway,
    repo: &Path,
    base_ref: &str,
) -> Result<String> {
    if let Some(bundle) = base_ref.strip_prefix("bundle:") {
        let reference = bundle_branch_ref(shell, repo, bundle).await?;
        checked(shell, repo, &["fetch", bundle, &reference]).await?;
        commit_of(shell, repo, "FETCH_HEAD").await
    } else if ref_exists_locally(shell, repo, base_ref).await? {
        commit_of(shell, repo, base_ref).await
    } else {
        checked(shell, repo, &["fetch", "origin", base_ref]).await?;
        commit_of(shell, repo, "FETCH_HEAD").await
    }
}

/// The registered trunk a continuation is measured against: freshly fetched
/// `origin/<branch>`, or the local branch when origin cannot be reached.
///
/// The fetch takes no tags: measuring trunk needs only the branch, and a tag
/// configuration that would clobber a local tag must not fail it into the
/// fallback. The fallback keeps a bundle continuation working when origin is
/// down, which is when bundles get written. The local branch is what finalize
/// lands onto, so it is a truthful trunk for that run.
async fn continuation_trunk(shell: &dyn ShellGateway, repo: &Path, branch: &str) -> Result<String> {
    match checked(shell, repo, &["fetch", "--no-tags", "origin", branch]).await {
        Ok(_) => commit_of(shell, repo, "FETCH_HEAD").await,
        Err(error) => {
            tracing::warn!(
                %error,
                %branch,
                "could not fetch trunk for a continuation; measuring it against the local branch"
            );
            commit_of(shell, repo, &format!("refs/heads/{branch}")).await
        }
    }
}

/// Create a fresh branch and worktree from the current remote base (or a
/// preserved continuation ref) without touching the registered checkout.
///
/// A continuation starts from current trunk plus its preserved work: when the
/// preserved commit does not already contain trunk, it is rebased onto trunk
/// in the new workspace before any agent session. The preservation ref itself
/// is never rewritten; only the new workspace branch moves. A rebase that
/// conflicts is refused with a typed [`ContinuationConflict`] (reachable
/// through `anyhow::Error::downcast_ref`) and leaves nothing behind.
///
/// The worktree is created under `worktrees`, the Foundry worktrees root.
/// `workspace_id` names the workspace. Callers derive it from
/// [`crate::workspace`] — campaign cycles use an id that encodes the campaign
/// and cycle, so a cancellation can find an orphaned worktree without having
/// observed the run that created it; everything else uses the run id.
pub(crate) async fn prepare_task_workspace(
    shell: &dyn ShellGateway,
    worktrees: &Path,
    entry: &ProjectEntry,
    workspace_id: &str,
    base_ref: Option<&str>,
) -> Result<TaskWorkspace> {
    let (path, _) = task_workspace_paths(worktrees, &entry.name, workspace_id);
    ensure_disk_room(entry, &path, crate::run_home::disk_threshold())?;
    prepare_task_workspace_unchecked(shell, worktrees, entry, workspace_id, base_ref).await
}

/// Refuse to create a worktree on a filesystem that is low on space: a task
/// that runs out part-way leaves a half-written worktree and fails at
/// finalize ("Out of diskspace").
fn ensure_disk_room(
    entry: &ProjectEntry,
    worktree: &Path,
    threshold: foundry_sdk::disk::DiskThreshold,
) -> Result<()> {
    foundry_sdk::disk::ensure_room(
        &[
            PathBuf::from(&entry.path),
            worktree.to_path_buf(),
            crate::run_home::home(),
        ],
        threshold,
    )
    .map_err(|reason| anyhow::anyhow!(reason))
}

async fn prepare_task_workspace_unchecked(
    shell: &dyn ShellGateway,
    worktrees: &Path,
    entry: &ProjectEntry,
    workspace_id: &str,
    base_ref: Option<&str>,
) -> Result<TaskWorkspace> {
    let repo = Path::new(&entry.path);
    let (path, branch) = task_workspace_paths(worktrees, &entry.name, workspace_id);

    if path.present() {
        bail!("task worktree already exists: {}", path.display());
    }
    foundry_sdk::files::create_dir_all(path.parent().context("worktree path has no parent")?)
        .with_context(|| format!("create task worktree parent for {}", path.display()))?;

    let (source, trunk) = if let Some(reference) = base_ref {
        let preserved = continuation_commit(shell, repo, reference).await?;
        let trunk = continuation_trunk(shell, repo, &entry.branch).await?;
        (preserved, trunk)
    } else {
        checked(shell, repo, &["fetch", "origin", &entry.branch]).await?;
        let trunk = commit_of(shell, repo, "FETCH_HEAD").await?;
        (trunk.clone(), trunk)
    };

    let path_text = path.to_string_lossy().to_string();
    checked(shell, repo, &["worktree", "add", "-b", &branch, &path_text, &source]).await?;

    let actual = checked(shell, &path, &["rev-parse", "--show-toplevel"]).await?;
    let expected = path
        .resolved()
        .with_context(|| format!("canonicalize task worktree {}", path.display()))?;
    let actual = PathBuf::from(actual)
        .resolved()
        .context("canonicalize git-reported task worktree")?;
    if actual != expected {
        bail!(
            "task worktree confinement check failed: expected {}, git reported {}",
            expected.display(),
            actual.display()
        );
    }

    if let Some(reference) = base_ref
        && !is_ancestor(shell, repo, &trunk, &source).await?
        && let Err(error) = rebase_onto_trunk(shell, &path, reference, &source, &trunk).await
    {
        discard_refused_workspace(shell, repo, &path_text, &branch).await;
        return Err(error);
    }
    let commit = commit_of(shell, &path, "HEAD").await?;

    Ok(TaskWorkspace {
        path,
        branch,
        base: WorkspaceBase { commit, trunk },
    })
}

/// Replay the preserved work onto `trunk` inside the new workspace.
///
/// A conflict is aborted and returned as a [`ContinuationConflict`]; any other
/// rebase failure is an ordinary error.
async fn rebase_onto_trunk(
    shell: &dyn ShellGateway,
    worktree: &Path,
    base_ref: &str,
    preserved: &str,
    trunk: &str,
) -> Result<()> {
    let behind =
        checked(shell, worktree, &["rev-list", "--count", &format!("{preserved}..{trunk}")])
            .await?
            .parse::<u64>()
            .context("parse the count of trunk commits a continuation lacks")?;
    let rebase = shell.run(worktree, "git", &["rebase", trunk], None, None).await?;
    if rebase.success {
        return Ok(());
    }
    let files = checked(shell, worktree, &["diff", "--name-only", "--diff-filter=U"])
        .await
        .unwrap_or_default();
    // Best-effort: the workspace is discarded next whether or not the abort
    // succeeds; the abort only keeps that removal from tripping on a rebase
    // in progress.
    crate::workspace::run_best_effort(shell, worktree, &["rebase", "--abort"]).await;
    let files: Vec<String> = files.lines().map(str::to_string).collect();
    if files.is_empty() {
        bail!(
            "rebasing the continuation {base_ref} ({preserved}) onto trunk ({trunk}) failed: {}",
            git_failure_detail(&rebase.stderr)
        );
    }
    Err(ContinuationConflict {
        base_ref: base_ref.to_string(),
        preserved: preserved.to_string(),
        trunk: trunk.to_string(),
        behind,
        files,
    }
    .into())
}

/// Remove a workspace preparation created and then refused. It holds no agent
/// work: only the preserved commits, which stay at their own ref.
async fn discard_refused_workspace(
    shell: &dyn ShellGateway,
    repo: &Path,
    worktree: &str,
    branch: &str,
) {
    // Owner removal: preparation discards the workspace it just created and
    // refused, before any agent session wrote to it.
    crate::workspace::run_best_effort(shell, repo, &["worktree", "remove", "--force", worktree])
        .await;
    crate::workspace::run_best_effort(shell, repo, &["branch", "-D", branch]).await;
}

#[cfg(test)]
mod tests {
    use foundry_sdk::files::FileProbe as _;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    use anyhow::Result;
    use foundry_sdk::test_support::MemoryDir;

    use super::{ContinuationConflict, TaskWorkspace, prepare_task_workspace};
    use crate::blocks::test_helpers::git_repo::{self, CleanProcessShellGateway, commit, git};
    use crate::blocks::test_helpers::project_entry;
    use crate::gateway::fakes::{FakeShellGateway, exited, printed};

    /// The commit a continuation preserved, and the branch it is on.
    const PRESERVED: &str = "preserved1";
    const PRESERVED_BRANCH: &str = "foundry-task/preserved";
    const BUNDLE: &str = "/preserved/p/foundry-task-preserved.bundle";
    const TRUNK: &str = "trunk1";
    /// What preparation names the workspace of run `next` of project `p`.
    const WORKSPACE_BRANCH: &str = "foundry-task/p-next";

    /// What Git knows when a workspace is prepared. The default has the
    /// preserved branch locally, containing trunk, and an origin that answers.
    #[derive(Clone, Copy, Default)]
    struct Repository {
        /// The preserved branch or commit is not in the checkout.
        only_on_origin: bool,
        origin_down: bool,
        /// What `git bundle list-heads` prints for [`BUNDLE`].
        bundle_heads: &'static str,
        /// The preserved commit lacks one trunk commit.
        behind_trunk: bool,
        /// Replaying the preserved commit onto trunk conflicts in these files.
        conflicts_in: &'static str,
    }

    struct Prepared {
        workspace: Result<TaskWorkspace>,
        /// Each Git command as one line, with whether it ran in the workspace.
        sent: Vec<(bool, String)>,
        path: PathBuf,
        _dir: MemoryDir,
    }

    impl Prepared {
        fn sent(&self, prefix: &str) -> bool {
            self.sent.iter().any(|(_, command)| command.starts_with(prefix))
        }

        fn workspace(self) -> TaskWorkspace {
            self.workspace.unwrap()
        }
    }

    /// Prepare run `next` of project `p` from `base_ref`, answering only the
    /// Git commands preparation issues.
    async fn prepare(repository: Repository, base_ref: Option<&str>) -> Prepared {
        let dir = MemoryDir::new();
        let checkout = dir.path().join("checkout");
        let worktrees = dir.path().join("worktrees");
        let path = worktrees.join("p/next");
        // `FETCH_HEAD`, and the workspace's `HEAD`.
        let heads = Mutex::new((String::new(), String::new()));
        let workspace_dir = path.clone();
        let shell = FakeShellGateway::answering(move |call| {
            let in_workspace = Path::new(&call.working_dir) == workspace_dir;
            let mut heads = heads.lock().unwrap();
            let args = call.args();
            Ok(match (in_workspace, args.as_slice()) {
                (false, ["bundle", "list-heads", BUNDLE]) => printed(repository.bundle_heads),
                (
                    false,
                    ["fetch", BUNDLE, "refs/heads/foundry-task/preserved"]
                    | ["fetch", "origin", PRESERVED_BRANCH],
                ) => {
                    heads.0 = PRESERVED.to_string();
                    printed("")
                }
                (false, ["fetch", "--no-tags", "origin", "main"]) if repository.origin_down => {
                    exited(128, "fatal: Could not read from remote repository.\n")
                }
                (false, ["fetch", "--no-tags", "origin", "main"] | ["fetch", "origin", "main"]) => {
                    heads.0 = TRUNK.to_string();
                    printed("")
                }
                (false, ["rev-parse", "--verify", "--quiet", _]) => {
                    exited(i32::from(repository.only_on_origin), "")
                }
                (false, ["rev-parse", "--verify", "FETCH_HEAD^{commit}"]) => {
                    printed(format!("{}\n", heads.0))
                }
                (
                    false,
                    [
                        "rev-parse",
                        "--verify",
                        "foundry-task/preserved^{commit}" | "preserved1^{commit}",
                    ],
                ) => printed(format!("{PRESERVED}\n")),
                (false, ["rev-parse", "--verify", "refs/heads/main^{commit}"]) => {
                    printed(format!("{TRUNK}\n"))
                }
                (false, ["worktree", "add", "-b", WORKSPACE_BRANCH, path, commit]) => {
                    assert_eq!(Path::new(path), workspace_dir);
                    foundry_sdk::files::create_dir_all(path)?;
                    heads.1 = (*commit).to_string();
                    printed("")
                }
                (true, ["rev-parse", "--show-toplevel"]) => {
                    printed(format!("{}\n", call.working_dir))
                }
                (false, ["merge-base", "--is-ancestor", TRUNK, PRESERVED]) => {
                    exited(i32::from(repository.behind_trunk), "")
                }
                (true, ["rev-list", "--count", "preserved1..trunk1"]) => printed("1\n"),
                (true, ["rebase", TRUNK]) if !repository.conflicts_in.is_empty() => {
                    exited(1, "error: could not apply preserved1... preserved slice\n")
                }
                (true, ["rebase", TRUNK]) => {
                    heads.1 = format!("{TRUNK}+{PRESERVED}");
                    printed("")
                }
                (true, ["diff", "--name-only", "--diff-filter=U"]) => {
                    printed(repository.conflicts_in)
                }
                (true, ["rebase", "--abort"]) | (false, ["branch", "-D", WORKSPACE_BRANCH]) => {
                    printed("")
                }
                (false, ["worktree", "remove", "--force", path]) => {
                    foundry_sdk::files::remove_dir_all(path)?;
                    printed("")
                }
                (true, ["rev-parse", "--verify", "HEAD^{commit}"]) => {
                    printed(format!("{}\n", heads.1))
                }
                other => panic!("unexpected git {other:?}"),
            })
        });
        let entry = project_entry("p", checkout.to_str().unwrap());
        let workspace = prepare_task_workspace(&*shell, &worktrees, &entry, "next", base_ref).await;
        Prepared {
            workspace,
            sent: sent(&shell, &path),
            path,
            _dir: dir,
        }
    }

    fn sent(shell: &Arc<FakeShellGateway>, workspace: &Path) -> Vec<(bool, String)> {
        shell
            .invocations()
            .iter()
            .map(|call| (Path::new(&call.working_dir) == workspace, call.args.join(" ")))
            .collect()
    }

    #[tokio::test]
    async fn a_task_that_continues_nothing_starts_on_freshly_fetched_trunk() {
        let prepared = prepare(Repository::default(), None).await;
        assert!(prepared.sent("fetch origin main"));

        let workspace = prepared.workspace();
        assert_eq!(workspace.base.commit, TRUNK);
        assert_eq!(workspace.base.trunk, TRUNK);
        assert_eq!(workspace.branch, WORKSPACE_BRANCH);
    }

    /// A landing pushes trunk only, so its task branch never reached origin.
    /// What it reports as preserved is the landed commit, which the checkout
    /// holds, so the next task starts there without asking origin for a branch.
    #[tokio::test]
    async fn prepare_task_workspace_uses_landed_commit_without_remote_branch() {
        let prepared = prepare(Repository::default(), Some(PRESERVED)).await;
        assert!(!prepared.sent("fetch origin"), "{:?}", prepared.sent);

        assert_eq!(prepared.workspace().base.commit, PRESERVED);
    }

    #[tokio::test]
    async fn prepare_task_workspace_fetches_non_landed_preservation_branch() {
        let repository = Repository {
            only_on_origin: true,
            ..Repository::default()
        };

        let prepared = prepare(repository, Some(PRESERVED_BRANCH)).await;

        assert_eq!(
            prepared.sent[..2],
            [
                (false, "rev-parse --verify --quiet foundry-task/preserved".to_string()),
                (false, "fetch origin foundry-task/preserved".to_string()),
            ]
        );
        assert_eq!(prepared.workspace().base.commit, PRESERVED);
    }

    /// The whole point of the bundle fallback is that the next cycle can carry
    /// the work forward. Bundles that recorded only the task branch advertised
    /// no HEAD, so the resume fetch died with "couldn't find remote ref HEAD"
    /// and escalated two client campaigns as `runner_error`. Resume names the
    /// branch the bundle carries, and measures against local trunk when origin,
    /// whose absence is why bundles are written, is still down.
    #[tokio::test]
    async fn work_preserved_to_a_bundle_resumes_into_the_next_task_workspace() {
        let repository = Repository {
            origin_down: true,
            bundle_heads: "preserved1 HEAD\npreserved1 refs/heads/foundry-task/preserved\n",
            ..Repository::default()
        };

        let prepared = prepare(repository, Some(&format!("bundle:{BUNDLE}"))).await;

        assert!(prepared.sent("rev-parse --verify refs/heads/main^{commit}"));
        let workspace = prepared.workspace();
        assert_eq!(workspace.base.commit, PRESERVED);
        assert_eq!(workspace.base.trunk, TRUNK);
    }

    /// Bundles already sitting in `~/.foundry/preserved` hold real client work
    /// and predate the HEAD fix, so resume must not depend on their format.
    #[tokio::test]
    async fn legacy_bundle_without_head_still_resumes() {
        let repository = Repository {
            bundle_heads: "preserved1 refs/heads/foundry-task/preserved\n",
            ..Repository::default()
        };

        let prepared = prepare(repository, Some(&format!("bundle:{BUNDLE}"))).await;

        assert_eq!(prepared.workspace().base.commit, PRESERVED);
    }

    /// The mojentic-sw cycle 15 case, resolved at the start: trunk moved after
    /// the preserved cycle, so the next cycle starts from trunk plus that
    /// work, and the preservation ref is left exactly where it was.
    #[tokio::test]
    async fn a_continuation_behind_trunk_starts_from_trunk_plus_its_preserved_work() {
        let repository = Repository {
            behind_trunk: true,
            ..Repository::default()
        };

        let prepared = prepare(repository, Some(PRESERVED_BRANCH)).await;

        assert!(
            prepared.sent.contains(&(true, "rebase trunk1".to_string())),
            "only the workspace's own branch is rebased: {:?}",
            prepared.sent
        );
        assert!(
            !prepared.sent.iter().any(|(_, sent)| sent.starts_with("branch")
                || sent.starts_with("push")
                || sent.starts_with("update-ref")),
            "the preservation ref must not be rewritten: {:?}",
            prepared.sent
        );
        assert!(prepared.path.present());
        let workspace = prepared.workspace();
        assert_eq!(workspace.base.commit, "trunk1+preserved1");
        assert_eq!(workspace.base.trunk, TRUNK);
    }

    /// A continuation that already contains trunk starts exactly where it was
    /// preserved, as it always did.
    #[tokio::test]
    async fn an_up_to_date_continuation_starts_exactly_on_its_preserved_commit() {
        let prepared = prepare(Repository::default(), Some(PRESERVED_BRANCH)).await;
        assert!(!prepared.sent("rebase"), "{:?}", prepared.sent);

        let workspace = prepared.workspace();
        assert_eq!(workspace.base.commit, PRESERVED);
        assert_eq!(workspace.base.trunk, TRUNK);
    }

    /// Preserved work that conflicts with trunk cannot be carried by an agent
    /// that may not rewrite history, so it is refused before any session,
    /// naming the files, with nothing left behind and the preserved ref intact.
    #[tokio::test]
    async fn a_conflicting_continuation_is_refused_before_any_session_and_leaves_nothing_behind() {
        let repository = Repository {
            behind_trunk: true,
            conflicts_in: "README.md\n",
            ..Repository::default()
        };

        let prepared = prepare(repository, Some(PRESERVED_BRANCH)).await;

        let refused: Vec<&str> = prepared
            .sent
            .iter()
            .map(|(_, command)| command.as_str())
            .skip_while(|command| *command != "rebase trunk1")
            .collect();
        assert_eq!(
            refused,
            [
                "rebase trunk1",
                "diff --name-only --diff-filter=U",
                "rebase --abort",
                &format!("worktree remove --force {}", prepared.path.display()),
                "branch -D foundry-task/p-next",
            ],
            "the workspace and its branch go; no command names the preservation ref"
        );
        assert!(!prepared.path.present(), "the refused worktree must be removed");
        let Err(error) = prepared.workspace else {
            panic!("a conflicting continuation must be refused");
        };
        assert_eq!(
            error.downcast_ref::<ContinuationConflict>().expect("the refusal is typed"),
            &ContinuationConflict {
                base_ref: PRESERVED_BRANCH.to_string(),
                preserved: PRESERVED.to_string(),
                trunk: TRUNK.to_string(),
                behind: 1,
                files: vec!["README.md".to_string()],
            }
        );
        let message = error.to_string();
        assert!(message.contains("before any agent session"), "{message}");
        assert!(message.contains("README.md"), "{message}");
    }

    // --- real Git: bundles and rebases ----------------------------------------

    /// A checkout with one commit on [`PRESERVED_BRANCH`], and that commit.
    fn preserving(file: &str, contents: &str) -> (git_repo::Repo, String) {
        let repo = git_repo::repo();
        git(&repo.work, &["checkout", "-q", "-b", PRESERVED_BRANCH]);
        commit(&repo.work, file, contents, "preserved slice");
        let preserved = git(&repo.work, &["rev-parse", "HEAD"]);
        git(&repo.work, &["checkout", "-q", "main"]);
        (repo, preserved)
    }

    async fn prepare_real(
        repo: &git_repo::Repo,
        id: &str,
        base_ref: &str,
    ) -> Result<TaskWorkspace> {
        let entry = project_entry("p", repo.work.to_str().unwrap());
        prepare_task_workspace(
            &CleanProcessShellGateway,
            &repo.worktrees(),
            &entry,
            id,
            Some(base_ref),
        )
        .await
    }

    /// A bundle `preserve` wrote and one from before it recorded `HEAD` both
    /// resume once the branch they carry is gone and origin is unreachable.
    #[tokio::test]
    #[ignore = "integration: real git"]
    async fn real_git_resumes_from_bundles_with_and_without_head() {
        let (repo, preserved) = preserving("feature.txt", "preserved slice\n");
        let absent = repo.work.with_file_name("absent.git");
        git(&repo.work, &["remote", "set-url", "origin", absent.to_str().unwrap()]);
        git(&repo.work, &["checkout", "-q", PRESERVED_BRANCH]);
        let current = crate::workspace::preserve(
            &CleanProcessShellGateway,
            &repo.work.with_file_name("preserved"),
            &repo.work,
            "p",
            PRESERVED_BRANCH,
        )
        .await
        .unwrap();
        assert!(current.starts_with("bundle:"), "{current}");
        let legacy = repo.work.with_file_name("legacy.bundle");
        let legacy = legacy.to_str().unwrap();
        git(&repo.work, &["bundle", "create", legacy, PRESERVED_BRANCH]);
        assert!(!git(&repo.work, &["bundle", "list-heads", legacy]).contains(" HEAD"));
        git(&repo.work, &["checkout", "-q", "main"]);
        git(&repo.work, &["branch", "-D", PRESERVED_BRANCH]);

        for (id, bundle) in [("current", current), ("legacy", format!("bundle:{legacy}"))] {
            let next = prepare_real(&repo, id, &bundle).await.unwrap();
            assert_eq!(git(&next.path, &["rev-parse", "HEAD"]), preserved, "{id}");
            assert!(next.path.join("feature.txt").present(), "{id}");
        }
    }

    /// A clean replay carries both histories; a conflicting one is named and
    /// leaves the checkout as it was. The preservation ref never moves.
    #[tokio::test]
    #[ignore = "integration: real git"]
    async fn real_git_replays_preserved_work_onto_trunk_or_names_the_conflict() {
        let (repo, preserved) = preserving("feature.txt", "preserved work\n");
        commit(&repo.work, "trunk.txt", "trunk work\n", "trunk moved on");
        git(&repo.work, &["push", "-q", "origin", "main"]);
        let trunk = git(&repo.work, &["rev-parse", "HEAD"]);
        let next = prepare_real(&repo, "clean", PRESERVED_BRANCH).await.unwrap();
        assert_eq!(git(&next.path, &["rev-parse", "HEAD^"]), trunk);
        assert_eq!(git(&next.path, &["log", "-1", "--format=%s"]), "preserved slice");
        assert!(next.path.join("feature.txt").present() && next.path.join("trunk.txt").present());
        assert_eq!(next.base.commit, git(&next.path, &["rev-parse", "HEAD"]));
        assert_eq!(next.base.trunk, trunk);
        assert_eq!(git(&repo.work, &["rev-parse", PRESERVED_BRANCH]), preserved);

        let (repo, preserved) = preserving("README.md", "preserved edit\n");
        commit(&repo.work, "README.md", "trunk edit\n", "trunk moved on");
        git(&repo.work, &["push", "-q", "origin", "main"]);
        let Err(error) = prepare_real(&repo, "conflict", PRESERVED_BRANCH).await else {
            panic!("a conflicting continuation must be refused");
        };
        let conflict = error.downcast_ref::<ContinuationConflict>().expect("typed");
        assert_eq!(conflict.files, ["README.md"]);
        assert_eq!(conflict.behind, 1);
        assert_eq!(conflict.preserved, preserved);
        assert!(!repo.worktrees().join("p/conflict").present());
        assert_eq!(git(&repo.work, &["branch", "--list", "foundry-task/p-conflict"]), "");
        assert_eq!(git(&repo.work, &["rev-parse", PRESERVED_BRANCH]), preserved);
        assert_eq!(git(&repo.work, &["status", "--porcelain"]), "");
    }

    #[test]
    fn a_low_disk_refuses_the_worktree_before_anything_is_written() {
        use foundry_sdk::disk::DiskThreshold;
        let dir = MemoryDir::new();
        let entry = project_entry("p", dir.path().to_str().unwrap());
        let worktree = dir.path().join("worktrees/p/abc");
        let off = DiskThreshold {
            min_free_bytes: 0,
            min_free_percent: 0,
        };
        assert!(super::ensure_disk_room(&entry, &worktree, off).is_ok());
        let impossible = DiskThreshold {
            min_free_bytes: u64::MAX,
            min_free_percent: 101,
        };
        let err = super::ensure_disk_room(&entry, &worktree, impossible).unwrap_err();
        assert!(err.to_string().starts_with("insufficient disk: "), "{err}");
        assert!(!worktree.present());
    }
}
