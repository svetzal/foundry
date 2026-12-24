use foundry_sdk::files::FileProbe as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use anyhow::Result;
use foundry_sdk::campaign::CampaignStore;
use foundry_sdk::work_item::{WorkItemState, WorkItemStore, ledger_write_gate};

use foundry_sdk::event::{Event, EventType};
use foundry_sdk::payload::ProjectValidationCompletedPayload;
use foundry_sdk::registry::Registry;
use foundry_sdk::task_block::{BlockKind, TaskBlock, TaskBlockResult};

use crate::gateway::ShellGateway;

/// Housekeeping after successful validation, without disposing of live or unpreserved work.
///
/// Deletes merged branches with `git branch -d`, except live-item branches and
/// recorded preservation refs. Prunes metadata for missing worktree directories.
/// Removes an existing secondary worktree only inside the project's Foundry root,
/// with no live ledger owner or active campaign cycle, no uncommitted changes,
/// and no commits absent from every remote-tracking ref. Every retained worktree
/// is named with its reason in the summary and structured log.
/// State is reloaded under the daemon's ledger gate immediately before deletion;
/// locks are released before Git I/O. Git failures retain work and are reported.
pub struct CleanupBranches {
    registry: Arc<RwLock<Registry>>,
    shell: Arc<dyn ShellGateway>,
    paths: CleanupPaths,
}

#[derive(Clone)]
struct CleanupPaths {
    ledger: PathBuf,
    campaigns: PathBuf,
    worktrees: PathBuf,
}

impl CleanupBranches {
    pub fn new(registry: Arc<RwLock<Registry>>) -> Self {
        Self {
            registry,
            shell: Arc::new(crate::gateway::ProcessShellGateway),
            paths: CleanupPaths {
                ledger: foundry_sdk::paths::work_items_path(),
                campaigns: foundry_sdk::paths::campaigns_path(),
                worktrees: foundry_sdk::paths::worktrees_dir(),
            },
        }
    }

    /// The block over `shell`, reading ownership from `ledger` and `campaigns`
    /// and removing worktrees only under `worktrees`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_gateways(
        registry: Arc<RwLock<Registry>>,
        shell: Arc<dyn ShellGateway>,
        ledger: PathBuf,
        campaigns: PathBuf,
        worktrees: PathBuf,
    ) -> Self {
        Self {
            registry,
            shell,
            paths: CleanupPaths {
                ledger,
                campaigns,
                worktrees,
            },
        }
    }
}

fn live(state: WorkItemState) -> bool {
    matches!(state, WorkItemState::Submitted | WorkItemState::Queued | WorkItemState::Running)
}

fn same_ref(reference: &str, branch: &str) -> bool {
    reference.strip_prefix("refs/heads/").unwrap_or(reference) == branch
        || reference.strip_prefix("refs/remotes/origin/") == Some(branch)
        || reference.strip_prefix("origin/") == Some(branch)
}

fn same_worktree(left: &Path, right: &Path) -> bool {
    left == right
        || match (left.resolved(), right.resolved()) {
            (Ok(left), Ok(right)) => left == right,
            _ => false,
        }
}

fn protection(
    store: &WorkItemStore,
    project: &str,
    worktree: Option<&Path>,
    branch: Option<&str>,
) -> Option<String> {
    for item in &store.items {
        let disposition = item.disposition.as_ref();
        if live(item.state) {
            // A dispatch is durable before its workspace is recorded. Unknown
            // workspace evidence cannot prove that this candidate is unowned.
            let owns = disposition.map_or(item.project == project, |d| {
                worktree.is_some_and(|path| {
                    d.worktree
                        .as_ref()
                        .map_or(item.project == project, |w| same_worktree(Path::new(w), path))
                }) || branch.is_some_and(|b| {
                    d.task_branch.as_ref().map_or(item.project == project, |r| same_ref(r, b))
                })
            });
            if owns {
                return Some(format!("owned by live work item {}", item.id));
            }
        }
        if let Some(b) = branch
            && disposition
                .and_then(|d| d.preservation_ref.as_deref())
                .is_some_and(|r| same_ref(r, b))
        {
            return Some(format!("recorded preservation ref for work item {}", item.id));
        }
    }
    None
}

/// Read durable ownership without carrying either store lock into Git I/O.
fn ownership_reason(
    project: &str,
    worktree: Option<&Path>,
    branch: Option<&str>,
    paths: &CleanupPaths,
) -> Result<Option<String>> {
    let campaigns = CampaignStore::lock_exclusive(&paths.campaigns)?;
    let _gate = ledger_write_gate().lock().map_err(|e| anyhow::anyhow!("ledger gate: {e}"))?;
    let store = WorkItemStore::load(&paths.ledger)?;
    if let Some(reason) = protection(&store, project, worktree, branch) {
        return Ok(Some(reason));
    }
    for campaign in &campaigns.store.campaigns {
        let workspace_id =
            worktree.and_then(|wt| wt.file_name()).and_then(|n| n.to_str()).or_else(|| {
                branch.and_then(|b| {
                    b.strip_prefix(&format!("foundry-task/{}-", crate::workspace::slug(project)))
                })
            });
        if campaign.project == project
            && !campaign.status.is_terminal()
            && campaign.objective_history.iter().any(|cycle| cycle.outcome.is_none())
            && workspace_id
                .is_some_and(|id| crate::workspace::is_campaign_workspace(&campaign.name, id))
        {
            return Ok(Some(format!("owned by active campaign cycle {}", campaign.name)));
        }
    }
    Ok(None)
}

/// Shared guard for non-owner branch and worktree removal.
async fn guarded_delete(
    project: String,
    repo: PathBuf,
    worktree: Option<PathBuf>,
    branch: Option<String>,
    shell: Arc<dyn ShellGateway>,
    paths: CleanupPaths,
) -> Result<Option<String>> {
    if let Some(reason) =
        ownership_reason(&project, worktree.as_deref(), branch.as_deref(), &paths)?
    {
        return Ok(Some(reason));
    }
    if let Some(wt) = &worktree {
        let root = paths.worktrees.join(crate::workspace::slug(&project)).resolved()?;
        let canonical = wt.resolved()?;
        if canonical == root || !canonical.starts_with(&root) {
            return Ok(Some("not Foundry-owned".into()));
        }
        let status = crate::workspace::checked(
            shell.as_ref(),
            wt,
            &[
                "status",
                "--porcelain",
                "--untracked-files=all",
                "--ignored",
            ],
        )
        .await?;
        let unpushed = crate::workspace::checked(
            shell.as_ref(),
            wt,
            &["rev-list", "HEAD", "--not", "--remotes"],
        )
        .await?;
        if !status.is_empty() || !unpushed.is_empty() {
            return Ok(Some("holds unpreserved work".into()));
        }
    }
    // RecordWorkItem admits a live item on ExecutionRequested, before ExecutePlan
    // creates the workspace on PlanCompleted; resume admission also precedes dispatch.
    // The path is recorded AFTER `git worktree add`, so missing workspace evidence
    // protects every candidate in that project. Creation refuses an existing path
    // (task_workspace::prepare_task_workspace_unchecked): an admission after this
    // check cannot adopt the existing candidate being removed. No lock spans Git I/O.
    if let Some(reason) =
        ownership_reason(&project, worktree.as_deref(), branch.as_deref(), &paths)?
    {
        return Ok(Some(reason));
    }
    if let Some(wt) = &worktree {
        let text = wt.to_string_lossy();
        crate::workspace::checked(shell.as_ref(), &repo, &["worktree", "remove", &text]).await?;
    } else if let Some(branch) = &branch {
        crate::workspace::checked(shell.as_ref(), &repo, &["branch", "-d", branch]).await?;
    }
    Ok(None)
}

/// Delete local branches that are fully merged into `target_branch`.
async fn cleanup_merged_branches(
    project: &str,
    path: &Path,
    target_branch: &str,
    shell: Arc<dyn ShellGateway>,
    paths: &CleanupPaths,
) -> Vec<String> {
    let mut deleted = Vec::new();

    // Best-effort: branch housekeeping must not fail an already validated workflow;
    // Git failures are logged and leave the branch intact.
    let result =
        match shell.run(path, "git", &["branch", "--merged", target_branch], None, None).await {
            Ok(r) => r,
            Err(err) => {
                tracing::warn!(%project, error = %err, "failed to list merged branches");
                return deleted;
            }
        };

    if !result.success {
        tracing::warn!(%project, stderr = %result.stderr.trim(), "git branch --merged failed");
        return deleted;
    }

    for line in result.stdout.lines() {
        let branch = line.trim();

        // Skip the current branch marker, empty lines, and the target branch itself.
        if branch.is_empty()
            || branch.starts_with('*')
            || branch.starts_with('+')
            || branch == target_branch
        {
            continue;
        }

        match guarded_delete(
            project.into(),
            path.into(),
            None,
            Some(branch.into()),
            Arc::clone(&shell),
            paths.clone(),
        )
        .await
        {
            Ok(None) => deleted.push(branch.to_string()),
            Ok(Some(reason)) => tracing::info!(%project, %branch, %reason, "keeping merged branch"),
            Err(error) => {
                tracing::warn!(%project, %branch, %error, "branch delete failed; retained");
            }
        }
    }

    deleted
}

/// Consider secondary worktrees individually; listing never establishes ownership.
async fn remove_worktrees(
    project: &str,
    path: &Path,
    shell: Arc<dyn ShellGateway>,
    paths: &CleanupPaths,
    porcelain_output: &str,
) -> (usize, Vec<String>) {
    let mut removed = 0;
    let mut kept = Vec::new();
    for block in porcelain_output.split("\n\n").skip(1) {
        let Some(wt_path) = block
            .lines()
            .find_map(|l| l.strip_prefix("worktree "))
            .filter(|p| !p.is_empty())
        else {
            continue;
        };
        let wt = Path::new(wt_path);
        let root = paths.worktrees.join(crate::workspace::slug(project));
        let owned = match (wt.resolved(), root.resolved()) {
            (Ok(wt), Ok(root)) => wt != root && wt.starts_with(root),
            _ => false,
        };
        let reason = if owned {
            match guarded_delete(
                project.into(),
                path.into(),
                Some(wt.into()),
                None,
                Arc::clone(&shell),
                paths.clone(),
            )
            .await
            {
                Ok(reason) => reason,
                Err(error) => {
                    tracing::warn!(%project, worktree = %wt_path, %error, "worktree retained: safety check or removal failed");
                    Some(format!("safety check or removal failed: {error}"))
                }
            }
        } else {
            Some("not Foundry-owned".to_string())
        };
        if let Some(reason) = reason {
            tracing::info!(%project, worktree = %wt_path, %reason, "keeping worktree");
            kept.push(format!("{wt_path}: {reason}"));
        } else {
            removed += 1;
        }
    }
    (removed, kept)
}

/// Remove stale git worktrees.
///
/// Runs `git worktree prune` to clean up worktree metadata for directories
/// that no longer exist, then considers secondary worktrees under the Foundry project root. Only clean,
/// remotely preserved worktrees without live owners can be removed.
async fn cleanup_stale_worktrees(
    project: &str,
    path: &Path,
    shell: Arc<dyn ShellGateway>,
    paths: &CleanupPaths,
) -> (usize, Vec<String>) {
    // Best-effort: pruning only removes obsolete metadata; failure does not
    // prevent checking existing worktrees and is logged below.
    match shell.run(path, "git", &["worktree", "prune"], None, None).await {
        Ok(r) if r.success => {
            tracing::debug!(%project, "git worktree prune succeeded");
        }
        Ok(r) => {
            tracing::warn!(%project, stderr = %r.stderr.trim(), "git worktree prune failed");
        }
        Err(err) => {
            tracing::warn!(%project, error = %err, "git worktree prune error");
        }
    }

    // List remaining worktrees; each candidate still needs a fresh safety check.
    let result =
        match shell.run(path, "git", &["worktree", "list", "--porcelain"], None, None).await {
            Ok(r) if r.success => r,
            Ok(r) => {
                tracing::warn!(%project, stderr = %r.stderr.trim(), "git worktree list failed");
                return (0, vec![format!("worktree listing failed: {}", r.stderr.trim())]);
            }
            Err(err) => {
                tracing::warn!(%project, error = %err, "git worktree list error");
                return (0, vec![format!("worktree listing failed: {err}")]);
            }
        };

    remove_worktrees(project, path, shell, paths, &result.stdout).await
}

fn accepts_cleanup(trigger: &Event) -> bool {
    trigger
        .parse_payload::<ProjectValidationCompletedPayload>()
        .is_ok_and(|p| p.status == "ok")
}

impl TaskBlock for CleanupBranches {
    task_block_meta! {
        name: "Cleanup Branches",
        kind: Observer,
        sinks_on: [ProjectValidationCompleted],
    }

    fn accepts(&self, trigger: &Event) -> bool {
        accepts_cleanup(trigger)
    }

    fn execute(&self, trigger: &Event) -> foundry_sdk::task_block::BlockFuture<'_> {
        let project = trigger.project.clone();
        let shell = Arc::clone(&self.shell);
        let paths = self.paths.clone();

        // Extract registry data before the async boundary — the RwLock guard must not cross .await.
        let entry = match super::read_registry(&self.registry) {
            Ok(guard) => guard.find_project(&project).cloned(),
            Err(e) => return Box::pin(async move { Err(e) }),
        };

        Box::pin(async move {
            // accepts() already filtered non-ok validation events.
            let Some(entry) = entry else {
                return Ok(TaskBlockResult::success(
                    format!("Skipped: {project} not in registry"),
                    vec![],
                ));
            };

            let path = Path::new(&entry.path);
            let target_branch = &entry.branch;

            let deleted =
                cleanup_merged_branches(&project, path, target_branch, Arc::clone(&shell), &paths)
                    .await;
            let (worktrees_removed, kept) =
                cleanup_stale_worktrees(&project, path, shell, &paths).await;

            let mut summary = format!(
                "{project}: cleaned up {} merged branch(es), {} stale worktree(s)",
                deleted.len(),
                worktrees_removed,
            );
            if !kept.is_empty() {
                summary.push_str("; kept worktrees: ");
                summary.push_str(&kept.join("; "));
            }
            tracing::info!(%project, branches = deleted.len(), worktrees = worktrees_removed, "cleanup complete");

            Ok(TaskBlockResult::success(summary, vec![]))
        })
    }
}

#[cfg(test)]
mod tests {
    use foundry_sdk::files::FileProbe as _;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, RwLock};

    use foundry_sdk::campaign::CampaignStore;
    use foundry_sdk::event::{Event, EventType};
    use foundry_sdk::registry::{ActionFlags, ProjectEntry, Registry, Stack};
    use foundry_sdk::task_block::TaskBlock;
    use foundry_sdk::test_support::MemoryDir;
    use foundry_sdk::throttle::Throttle;
    use foundry_sdk::work_item::{
        WorkItem, WorkItemKind, WorkItemSpec, WorkItemState, WorkItemStore, WorkLane,
        ledger_write_gate,
    };

    use crate::gateway::ShellGateway;
    use crate::gateway::fakes::{FakeShellGateway, printed};
    use crate::shell::CommandResult;

    use super::{CleanupBranches, protection, same_worktree};

    /// The block over `shell`, with nothing in its ledger or campaign store.
    fn cleanup(registry: Arc<RwLock<Registry>>, shell: Arc<dyn ShellGateway>) -> CleanupBranches {
        let home = MemoryDir::new().keep();
        CleanupBranches::with_gateways(
            registry,
            shell,
            home.join("ledger.json"),
            home.join("campaigns.json"),
            home.join("worktrees"),
        )
    }

    fn make_registry(name: &str, path: &str) -> Arc<RwLock<Registry>> {
        Arc::new(RwLock::new(Registry {
            version: 2,
            projects: vec![ProjectEntry {
                name: name.to_string(),
                path: path.to_string(),
                stack: Stack::Rust,
                agent: String::new(),
                repo: String::new(),
                branch: "main".to_string(),
                skip: None,
                notes: None,
                actions: ActionFlags::default(),
                install: None,
                installs_skill: None,
                timeout_secs: None,
                audit_exceptions: Vec::new(),
                update_policy: None,
            }],
        }))
    }

    fn validation_ok(project: &str) -> Event {
        Event::new(
            EventType::ProjectValidationCompleted,
            project.to_string(),
            Throttle::Full,
            serde_json::json!({"project": project, "status": "ok", "has_gates": true}),
        )
    }

    fn validation_error(project: &str) -> Event {
        Event::new(
            EventType::ProjectValidationCompleted,
            project.to_string(),
            Throttle::Full,
            serde_json::json!({"project": project, "status": "error", "has_gates": false}),
        )
    }

    fn validation_skipped(project: &str) -> Event {
        Event::new(
            EventType::ProjectValidationCompleted,
            project.to_string(),
            Throttle::Full,
            serde_json::json!({"project": project, "status": "skipped", "has_gates": false}),
        )
    }

    fn ok(stdout: &str) -> CommandResult {
        CommandResult {
            stdout: stdout.to_string(),
            stderr: String::new(),
            exit_code: 0,
            success: true,
        }
    }

    // -- Metadata tests --

    assert_block_meta!(
        CleanupBranches::new(Arc::new(RwLock::new(Registry { version: 2, projects: vec![] }))),
        kind: Observer,
        sinks_on: [ProjectValidationCompleted],
    );

    // -- Self-filter tests (accepts()) --

    #[test]
    fn accepts_returns_false_when_validation_not_ok() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let registry = make_registry("my-project", dir.path().to_str().unwrap());
        let shell = FakeShellGateway::success();
        let block = cleanup(registry, shell);

        assert!(
            !block.accepts(&validation_error("my-project")),
            "should not accept error status"
        );
    }

    #[test]
    fn accepts_returns_false_when_validation_skipped() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let registry = make_registry("my-project", dir.path().to_str().unwrap());
        let shell = FakeShellGateway::success();
        let block = cleanup(registry, shell);

        assert!(
            !block.accepts(&validation_skipped("my-project")),
            "should not accept skipped status"
        );
    }

    #[test]
    fn accepts_returns_true_for_ok_status() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let registry = make_registry("my-project", dir.path().to_str().unwrap());
        let shell = FakeShellGateway::success();
        let block = cleanup(registry, shell);

        assert!(block.accepts(&validation_ok("my-project")), "should accept ok status");
    }

    #[tokio::test]
    async fn skips_when_project_not_in_registry() {
        let registry = Arc::new(RwLock::new(Registry {
            version: 2,
            projects: vec![],
        }));
        let shell = FakeShellGateway::success();
        let block = cleanup(registry, shell);

        let result = block.execute(&validation_ok("unknown")).await.unwrap();

        assert!(result.success);
        assert!(result.summary.contains("Skipped"));
    }

    // -- Branch cleanup tests --

    #[tokio::test]
    async fn deletes_merged_branches() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let registry = make_registry("my-project", dir.path().to_str().unwrap());

        // Sequence: git branch --merged → lists branches,
        //           git branch -d feat/old → success,
        //           git branch -d hopper/abc → success,
        //           git worktree prune → success,
        //           git worktree list --porcelain → main only
        let shell = FakeShellGateway::sequence(vec![
            // git branch --merged main
            ok("* main\n  feat/old\n  hopper/abc123\n"),
            // git branch -d feat/old
            ok("Deleted branch feat/old"),
            // git branch -d hopper/abc123
            ok("Deleted branch hopper/abc123"),
            // git worktree prune
            ok(""),
            // git worktree list --porcelain
            ok(&format!(
                "worktree {}\nHEAD abc123\nbranch refs/heads/main\n\n",
                dir.path().display()
            )),
        ]);
        let block = cleanup(registry, shell);

        let result = block.execute(&validation_ok("my-project")).await.unwrap();

        assert!(result.success);
        assert!(result.summary.contains("2 merged branch(es)"));
        assert!(result.summary.contains("0 stale worktree(s)"));
    }

    #[tokio::test]
    async fn skips_current_and_target_branch() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let registry = make_registry("my-project", dir.path().to_str().unwrap());

        // Only main listed (with * marker) — nothing to delete
        let shell = FakeShellGateway::sequence(vec![
            ok("* main\n"),
            // git worktree prune
            ok(""),
            // git worktree list --porcelain
            ok(&format!(
                "worktree {}\nHEAD abc123\nbranch refs/heads/main\n\n",
                dir.path().display()
            )),
        ]);
        let block = cleanup(registry, shell);

        let result = block.execute(&validation_ok("my-project")).await.unwrap();

        assert!(result.success);
        assert!(result.summary.contains("0 merged branch(es)"));
    }

    // -- Worktree cleanup tests --

    #[tokio::test]
    async fn keeps_non_foundry_worktrees() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let registry = make_registry("my-project", dir.path().to_str().unwrap());

        let worktree_path = format!("{}/.claude/worktrees/agent-abc123", dir.path().display());

        let shell = FakeShellGateway::sequence(vec![
            // git branch --merged main
            ok("* main\n"),
            // git worktree prune
            ok(""),
            // git worktree list --porcelain — main + stale worktree
            ok(&format!(
                "worktree {main}\nHEAD abc123\nbranch refs/heads/main\n\n\
                 worktree {wt}\nHEAD def456\nbranch refs/heads/worktree-agent-abc123\n\n",
                main = dir.path().display(),
                wt = worktree_path,
            )),
        ]);
        let block = cleanup(registry, shell);

        let result = block.execute(&validation_ok("my-project")).await.unwrap();

        assert!(result.success);
        assert!(result.summary.contains("not Foundry-owned"));
    }

    // -- No events emitted --

    #[tokio::test]
    async fn emits_no_downstream_events() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let registry = make_registry("my-project", dir.path().to_str().unwrap());

        let shell = FakeShellGateway::sequence(vec![
            ok("* main\n  old-branch\n"),
            ok("Deleted branch old-branch"),
            ok(""),
            ok(&format!(
                "worktree {}\nHEAD abc\nbranch refs/heads/main\n\n",
                dir.path().display()
            )),
        ]);
        let block = cleanup(registry, shell);

        let result = block.execute(&validation_ok("my-project")).await.unwrap();

        assert!(result.events.is_empty(), "cleanup should emit no downstream events");
    }

    // -- Graceful failure handling --

    #[tokio::test]
    async fn branch_list_failure_is_graceful() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let registry = make_registry("my-project", dir.path().to_str().unwrap());

        let shell = FakeShellGateway::sequence(vec![
            // git branch --merged fails
            CommandResult {
                stdout: String::new(),
                stderr: "not a git repository".to_string(),
                exit_code: 128,
                success: false,
            },
            // git worktree prune
            ok(""),
            // git worktree list --porcelain
            ok(&format!(
                "worktree {}\nHEAD abc\nbranch refs/heads/main\n\n",
                dir.path().display()
            )),
        ]);
        let block = cleanup(registry, shell);

        let result = block.execute(&validation_ok("my-project")).await.unwrap();

        assert!(result.success, "should succeed even when git commands fail");
        assert!(result.summary.contains("0 merged branch(es)"));
    }

    #[test]
    fn protection_covers_live_owners_and_preservation_refs_and_nothing_else() {
        let wt = Path::new("/worktrees/my-project/orphan");
        let store = |state: WorkItemState, disposition: serde_json::Value| WorkItemStore {
            version: 1,
            items: vec![item(state, disposition)],
        };
        let candidate = Some("candidate");
        let elsewhere = serde_json::json!({ "worktree": "/other", "task_branch": "other" });
        let this_worktree = serde_json::json!({ "worktree": wt, "task_branch": "other" });
        let this_branch = serde_json::json!({ "task_branch": "refs/heads/candidate" });
        let preserved = serde_json::json!({ "preservation_ref": "origin/candidate" });
        let none = serde_json::Value::Null;
        let live = Some("owned by live work item wi_live".to_string());
        let kept = Some("recorded preservation ref for work item wi_live".to_string());
        for (state, disposition, worktree, branch, expected) in [
            (WorkItemState::Running, &none, Some(wt), None, live.clone()),
            (WorkItemState::Queued, &none, None, candidate, live.clone()),
            (WorkItemState::Running, &this_worktree, Some(wt), None, live.clone()),
            (WorkItemState::Submitted, &this_branch, None, candidate, live),
            (WorkItemState::Running, &elsewhere, Some(wt), None, None),
            (WorkItemState::Running, &elsewhere, None, candidate, None),
            (WorkItemState::Preserved, &preserved, None, candidate, kept),
            (WorkItemState::Preserved, &preserved, None, Some("other"), None),
            (WorkItemState::Landed, &none, Some(wt), None, None),
        ] {
            assert_eq!(
                protection(&store(state, disposition.clone()), "my-project", worktree, branch),
                expected,
                "{state:?} {disposition}"
            );
        }
        // Without workspace evidence, a live item protects only its own project.
        assert_eq!(
            protection(&store(WorkItemState::Running, none), "another", Some(wt), candidate),
            None
        );
    }

    fn item(state: WorkItemState, disposition: serde_json::Value) -> WorkItem {
        let mut item = WorkItem::dispatched(
            WorkItemSpec {
                project: "my-project".into(),
                objective: "reviewed task".into(),
                kind: WorkItemKind::Task,
                lane: WorkLane::Interactive,
                origin: "test".into(),
                trace_id: None,
            },
            foundry_sdk::time::UtcDateTime::now(),
        );
        item.id = "wi_live".into();
        // Production dispatches can have no disposition until settlement.
        assert!(item.disposition.is_none());
        item.state = state;
        item.disposition = serde_json::from_value(disposition).unwrap();
        item
    }

    /// What the candidate worktree or branch is, and who owns it.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Scenario {
        Running,
        /// Owned through its exact path, by an item of another registration.
        Referenced,
        Manual,
        Orphan,
        Dirty,
        Unpushed,
        /// Admitted after Git listed the worktrees.
        AdmittedAfterListing,
        /// Admitted while Git inspects the candidate.
        AdmittedDuringGit,
        CampaignCycle,
        PreservationRef,
    }

    impl Scenario {
        fn admits_after(self, args: &[&str]) -> bool {
            match self {
                Self::AdmittedAfterListing => args == ["worktree", "list", "--porcelain"],
                Self::AdmittedDuringGit => args.first() == Some(&"status"),
                _ => false,
            }
        }

        /// Why cleanup keeps the worktree; `None` when it removes it.
        fn kept_because(self) -> Option<&'static str> {
            match self {
                Self::Orphan => None,
                Self::Manual => Some("not Foundry-owned"),
                Self::CampaignCycle => Some("owned by active campaign cycle mission"),
                Self::Dirty | Self::Unpushed => Some("holds unpreserved work"),
                Self::PreservationRef
                | Self::Running
                | Self::Referenced
                | Self::AdmittedAfterListing
                | Self::AdmittedDuringGit => Some("owned by live work item wi_live"),
            }
        }
    }

    /// The Foundry home a scenario runs in: its ledger, campaigns and
    /// worktrees root, and the candidate worktree inside or beside it.
    #[derive(Clone)]
    struct Home {
        root: PathBuf,
        worktrees: PathBuf,
        candidate: PathBuf,
    }

    impl Home {
        fn new(root: &Path, worktrees: PathBuf, scenario: Scenario) -> Self {
            let project = worktrees.join("my-project");
            foundry_sdk::files::create_dir_all(&project).unwrap();
            let candidate = match scenario {
                Scenario::Manual => root.join("manual"),
                Scenario::CampaignCycle => project.join("mission-c1-123abc"),
                _ => project.join("orphan"),
            };
            Self {
                root: root.to_path_buf(),
                worktrees,
                candidate,
            }
        }

        fn ledger(&self) -> PathBuf {
            self.root.join("ledger.json")
        }

        fn campaigns(&self) -> PathBuf {
            self.root.join("campaigns.json")
        }

        fn admit(&self, item: WorkItem) {
            // Cleanup must not hold this gate while Git runs; its future is
            // `Send`, so the compiler already refuses a guard held across it.
            let _gate = ledger_write_gate().lock().unwrap();
            let mut store = WorkItemStore::load(&self.ledger()).unwrap();
            store.items.push(item);
            store.save(&self.ledger()).unwrap();
        }

        fn record(&self, scenario: Scenario) {
            let none = serde_json::Value::Null;
            match scenario {
                Scenario::Running => self.admit(item(WorkItemState::Running, none)),
                Scenario::Referenced => {
                    let mut item = item(
                        WorkItemState::Running,
                        serde_json::json!({ "worktree": self.candidate }),
                    );
                    item.project = "other-registration".into();
                    self.admit(item);
                }
                Scenario::PreservationRef => self.admit(item(
                    WorkItemState::Preserved,
                    serde_json::json!({ "preservation_ref": "refs/heads/candidate" }),
                )),
                Scenario::CampaignCycle => {
                    let store: CampaignStore = serde_json::from_value(serde_json::json!({
                        "campaigns": [{ "name": "mission", "project": "my-project",
                            "mission": "review", "status": "active",
                            "objective_history": [{ "cycle": 1, "objective": "task" }] }]
                    }))
                    .unwrap();
                    store.save(&self.campaigns()).unwrap();
                }
                _ => {}
            }
        }

        async fn clean_up(&self, repo: &Path, shell: Arc<dyn ShellGateway>) -> String {
            let block = CleanupBranches::with_gateways(
                make_registry("my-project", repo.to_str().unwrap()),
                shell,
                self.ledger(),
                self.campaigns(),
                self.worktrees.clone(),
            );
            let result = block.execute(&validation_ok("my-project")).await.unwrap();
            assert!(result.success);
            result.summary
        }

        fn assert_outcome(&self, scenario: Scenario, summary: &str) {
            let Some(reason) = scenario.kept_because() else {
                assert!(!self.candidate.present(), "the orphan should be removed: {summary}");
                assert!(summary.contains("1 stale worktree(s)"), "{summary}");
                return;
            };
            assert!(self.candidate.present(), "validation destroyed the worktree: {summary}");
            assert!(summary.contains(reason), "{summary}");
            assert!(summary.contains(self.candidate.resolved().unwrap().to_str().unwrap()));
        }
    }

    /// Git as cleanup sees it: what it prints for a repository holding `home`'s
    /// candidate, and the removal of that worktree's directory.
    fn git_holding(home: &Home, repo: &Path, scenario: Scenario) -> Arc<FakeShellGateway> {
        let (home, repo) = (home.clone(), repo.to_path_buf());
        FakeShellGateway::answering(move |call| {
            let candidate = home.candidate.display();
            let args = call.args();
            let answer = match args.as_slice() {
                // `+` marks a branch another worktree has checked out.
                ["branch", "--merged", "main"] if scenario == Scenario::PreservationRef => {
                    printed("* main\n  candidate\n")
                }
                ["branch", "--merged", "main"] => printed("* main\n+ candidate\n"),
                ["worktree", "list", "--porcelain"] => printed(format!(
                    "worktree {}\nHEAD abc\nbranch refs/heads/main\n\n\
                     worktree {candidate}\nHEAD abc\nbranch refs/heads/candidate\n\n",
                    repo.display()
                )),
                ["status", ..] if scenario == Scenario::Dirty => printed("?? untracked\n"),
                ["rev-list", ..] if scenario == Scenario::Unpushed => printed("abc123\n"),
                ["worktree", "prune"] | ["status" | "rev-list", ..] => printed(""),
                ["worktree", "remove", path] => {
                    foundry_sdk::files::remove_dir_all(path)?;
                    printed("")
                }
                other => panic!("unexpected git {other:?}"),
            };
            if scenario.admits_after(&args) {
                home.admit(item(WorkItemState::Running, serde_json::Value::Null));
            }
            Ok(answer)
        })
    }

    async fn cleaning_up(scenario: Scenario) {
        let dir = MemoryDir::new();
        let repo = dir.path().join("repo");
        let home = Home::new(dir.path(), dir.path().join("worktrees"), scenario);
        foundry_sdk::files::create_dir_all(&home.candidate).unwrap();
        home.record(scenario);
        let summary = home.clean_up(&repo, git_holding(&home, &repo, scenario)).await;
        home.assert_outcome(scenario, &summary);
    }

    #[tokio::test]
    async fn running_task_survives_validation_and_review() {
        cleaning_up(Scenario::Running).await;
    }

    #[tokio::test]
    async fn handmade_worktree_survives_validation() {
        cleaning_up(Scenario::Manual).await;
    }

    #[tokio::test]
    async fn clean_foundry_orphan_is_removed() {
        cleaning_up(Scenario::Orphan).await;
    }

    #[tokio::test]
    async fn dirty_orphan_is_kept_and_reported() {
        cleaning_up(Scenario::Dirty).await;
    }

    #[tokio::test]
    async fn unpushed_orphan_is_kept_and_reported() {
        cleaning_up(Scenario::Unpushed).await;
    }

    #[tokio::test]
    async fn task_admitted_after_listing_keeps_worktree() {
        cleaning_up(Scenario::AdmittedAfterListing).await;
    }

    #[tokio::test]
    async fn task_admitted_during_git_inspection_keeps_worktree() {
        cleaning_up(Scenario::AdmittedDuringGit).await;
    }

    #[tokio::test]
    async fn active_campaign_cycle_survives_validation() {
        cleaning_up(Scenario::CampaignCycle).await;
    }

    #[tokio::test]
    async fn exact_live_worktree_reference_is_protected_across_registrations() {
        cleaning_up(Scenario::Referenced).await;
    }

    #[tokio::test]
    async fn recorded_preservation_branch_survives_validation() {
        let dir = MemoryDir::new();
        let repo = dir.path().join("repo");
        let home = Home::new(dir.path(), dir.path().join("worktrees"), Scenario::PreservationRef);
        foundry_sdk::files::create_dir_all(&home.candidate).unwrap();
        home.record(Scenario::PreservationRef);
        let git = git_holding(&home, &repo, Scenario::PreservationRef);

        let summary = home.clean_up(&repo, git.clone()).await;

        assert!(summary.contains("0 merged branch(es)"), "{summary}");
        assert!(git.invocations().iter().all(|call| !call.args().starts_with(&["branch", "-d"])));
    }

    #[test]
    fn one_worktree_named_two_ways_is_the_same_worktree() {
        let dir = MemoryDir::new();
        let worktree = dir.path().join("worktrees/orphan");
        foundry_sdk::files::create_dir_all(&worktree).unwrap();
        assert!(same_worktree(&dir.path().join("worktrees/../worktrees/orphan"), &worktree));
        assert!(!same_worktree(&dir.path().join("worktrees"), &worktree));
        // A worktree that is gone is only itself.
        let gone = dir.path().join("worktrees/gone");
        assert!(same_worktree(&gone, &gone));
        assert!(!same_worktree(&gone, &worktree));
    }

    /// [`cleaning_up`] against real Git, real worktrees and, when `aliased`, a
    /// worktrees root reached through a symbolic link.
    #[cfg(unix)]
    async fn cleaning_up_real_git(scenario: Scenario, aliased: bool) {
        use crate::blocks::test_helpers::git_repo::{CleanProcessShellGateway, commit, git, repo};
        let repo = repo();
        let dir = tempfile::tempdir().unwrap();
        let worktrees = dir.path().join("worktrees");
        if aliased {
            let actual = dir.path().join("actual-worktrees");
            foundry_sdk::files::create_dir_all(&actual).unwrap();
            std::os::unix::fs::symlink(actual, &worktrees).unwrap();
        }
        let home = Home::new(dir.path(), worktrees, scenario);
        let worktree = home.candidate.to_str().unwrap();
        git(&repo.work, &["worktree", "add", "-b", "candidate", worktree, "main"]);
        home.record(scenario);
        match scenario {
            Scenario::Dirty => {
                foundry_sdk::files::write(home.candidate.join("untracked"), "work").unwrap();
            }
            Scenario::Unpushed => commit(&home.candidate, "README.md", "unpreserved", "work"),
            Scenario::PreservationRef => {
                git(&home.candidate, &["checkout", "--detach"]);
            }
            _ => {}
        }
        let summary = home.clean_up(&repo.work, Arc::new(CleanProcessShellGateway)).await;
        if scenario == Scenario::PreservationRef {
            assert_eq!(
                git(&repo.work, &["rev-parse", "candidate"]),
                git(&repo.work, &["rev-parse", "main"]),
                "recorded preservation branch was deleted"
            );
        } else {
            home.assert_outcome(scenario, &summary);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "integration: real git"]
    async fn real_git_lists_inspects_and_removes_as_scripted() {
        for scenario in [
            Scenario::Orphan,
            Scenario::Dirty,
            Scenario::Unpushed,
            Scenario::Running,
            Scenario::PreservationRef,
        ] {
            cleaning_up_real_git(scenario, false).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "integration: real git and a symbolic link"]
    async fn real_git_worktrees_root_behind_a_symbolic_link_is_recognised() {
        cleaning_up_real_git(Scenario::Orphan, true).await;
        cleaning_up_real_git(Scenario::Referenced, true).await;
    }
}
