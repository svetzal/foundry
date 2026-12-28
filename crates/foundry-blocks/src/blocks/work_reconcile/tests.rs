//! Reconciliation against Git in memory, and three integration tests of real
//! Git under hostile configuration. Those run in child processes, which
//! isolates global Git and Foundry path settings from parallel tests.
use foundry_sdk::files::FileProbe as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio::process::Command;

use anyhow::Result;
use foundry_sdk::gateway::{CommandResult, ShellGateway};
use foundry_sdk::payload::WorkReconcileCompletedPayload;
use foundry_sdk::task_block::TaskBlock;
use foundry_sdk::test_support::{MemoryDir, MemoryGit};

use super::ReconcileWork;
use crate::blocks::test_helpers::{make_trigger, registry_with_project};

async fn git(path: &Path, args: &[&str]) -> String {
    let result = crate::shell::run(path, "git", args, None, None).await.unwrap();
    assert!(result.success, "git {args:?}: {}", result.stderr);
    result.stdout.trim_end().to_owned()
}

async fn tag_snapshot(path: &Path) -> Vec<(String, String, String)> {
    let refs = git(
        path,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/tags",
        ],
    )
    .await;
    let mut tags = Vec::new();
    for row in refs.lines() {
        let (name, oid) = row.split_once(' ').unwrap();
        tags.push((name.into(), oid.into(), git(path, &["cat-file", "-p", oid]).await));
    }
    tags
}

#[derive(Debug, PartialEq)]
struct Snapshot {
    fetch_head: Vec<u8>,
    tags: Vec<(String, String, String)>,
    index: Vec<u8>,
    contents: Vec<u8>,
    branches: String,
    remote: String,
    worktrees: String,
    bundle: Vec<u8>,
    history: Vec<u8>,
}

async fn snapshot(path: &Path, root: &Path) -> Snapshot {
    Snapshot {
        fetch_head: foundry_sdk::files::read(path.join(".git/FETCH_HEAD")).unwrap(),
        tags: tag_snapshot(path).await,
        index: foundry_sdk::files::read(path.join(".git/index")).unwrap(),
        contents: foundry_sdk::files::read(path.join("content")).unwrap(),
        branches: git(
            path,
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                "refs/heads",
            ],
        )
        .await,
        remote: git(path, &["ls-remote", "origin"]).await,
        worktrees: git(path, &["worktree", "list", "--porcelain"]).await,
        bundle: foundry_sdk::files::read(root.join("preserved.bundle")).unwrap(),
        history: foundry_sdk::files::read(root.join("events/prior.jsonl")).unwrap(),
    }
}

/// Runs every startup command for real, pausing immediately after its fetch
/// and before preparation can resolve `FETCH_HEAD` in worktree add.
struct InterleavedShell {
    reconciler: ReconcileWork,
    root: PathBuf,
    snapshots: Mutex<Option<(Snapshot, Snapshot)>>,
}

impl ShellGateway for InterleavedShell {
    fn run<'a>(
        &'a self,
        cwd: &'a Path,
        command: &'a str,
        args: &'a [&'a str],
        env: Option<&'a [(String, String)]>,
        timeout: Option<Duration>,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<CommandResult>> + Send + 'a>> {
        Box::pin(async move {
            let result = crate::shell::run(cwd, command, args, env, timeout).await?;
            if command == "git" && args.first() == Some(&"fetch") && result.success {
                // Startup must retain its normal behaviour. Enable the hostile
                // tag settings only for the interleaved reconciliation.
                let profile = std::env::var("RECONCILE_GIT_PROFILE").unwrap();
                let global = std::env::var("GIT_CONFIG_GLOBAL").unwrap();
                let settings = match profile.as_str() {
                    "global" => {
                        "[fetch]\nprune = true\npruneTags = true\n[remote \"origin\"]\ntagOpt = --tags\n"
                    }
                    "no-tags" => {
                        "[fetch]\nprune = true\npruneTags = true\n[remote \"origin\"]\nprune = true\npruneTags = true\ntagOpt = --no-tags\n"
                    }
                    _ => "",
                };
                foundry_sdk::files::write(&global, settings).unwrap();
                if profile == "origin" {
                    git(cwd, &["config", "remote.origin.prune", "true"]).await;
                    git(cwd, &["config", "remote.origin.pruneTags", "true"]).await;
                    git(cwd, &["config", "remote.origin.tagOpt", "--tags"]).await;
                }
                // Explicit tag refspecs in origin's configuration must also
                // stay outside reconciliation's branch-only fetch.
                git(
                    cwd,
                    &[
                        "config",
                        "--add",
                        "remote.origin.fetch",
                        "+refs/tags/*:refs/tags/*",
                    ],
                )
                .await;
                let config = git(cwd, &["config", "--show-origin", "--show-scope", "--list"]).await;
                println!("effective config ({profile}):\n{config}");
                assert!(config.contains("remote.origin.fetch=+refs/tags/*:refs/tags/*"));
                if profile != "default" {
                    let scope = if profile == "origin" {
                        "local"
                    } else {
                        "global"
                    };
                    assert!(config.contains(scope));
                    assert!(config.contains("prune=true"));
                    assert!(config.contains("prunetags=true"));
                    assert!(config.contains("remote.origin.tagopt="));
                }
                let before = snapshot(cwd, &self.root).await;
                let completion = self
                    .reconciler
                    .execute(&make_trigger(
                        foundry_sdk::event::EventType::WorkReconcileStarted,
                        "system",
                        serde_json::json!({}),
                    ))
                    .await?;
                let report: WorkReconcileCompletedPayload =
                    completion.events.last().unwrap().parse_payload()?;
                assert!(report.success, "{:?}", report.errors);
                let after = snapshot(cwd, &self.root).await;
                *self.snapshots.lock().unwrap() = Some((before, after));
            }
            Ok(result)
        })
    }
}

struct Fixture {
    checkout: PathBuf,
    base: String,
    competitor: String,
    preserved: String,
    trunk: String,
    tags: Vec<(String, String, String)>,
}

async fn fixture(root: &Path) -> Fixture {
    let remote = root.join("remote.git");
    let checkout = root.join("checkout");
    let producer = root.join("producer");
    git(root, &["init", "--bare", remote.to_str().unwrap()]).await;
    git(root, &["init", "-b", "main", producer.to_str().unwrap()]).await;
    git(&producer, &["config", "user.name", "Regression"]).await;
    git(&producer, &["config", "user.email", "regression@example.test"]).await;
    foundry_sdk::files::write(producer.join("content"), "base").unwrap();
    git(&producer, &["add", "content"]).await;
    git(&producer, &["commit", "-m", "base"]).await;
    let base = git(&producer, &["rev-parse", "HEAD"]).await;
    git(&producer, &["remote", "add", "origin", remote.to_str().unwrap()]).await;
    git(&producer, &["push", "origin", "main"]).await;
    git(
        root,
        &[
            "clone",
            "--branch",
            "main",
            remote.to_str().unwrap(),
            checkout.to_str().unwrap(),
        ],
    )
    .await;
    git(&checkout, &["config", "user.name", "Regression"]).await;
    git(&checkout, &["config", "user.email", "regression@example.test"]).await;
    git(&checkout, &["tag", "-a", "local-only", "-m", "local annotated object"]).await;
    git(&checkout, &["tag", "-a", "divergent", "-m", "local divergent object"]).await;
    let tags = tag_snapshot(&checkout).await;
    assert_eq!(
        tags.iter().map(|tag| tag.0.as_str()).collect::<Vec<_>>(),
        vec!["refs/tags/divergent", "refs/tags/local-only"]
    );

    // Distinct competing commits ensure replacing FETCH_HEAD cannot accidentally
    // select the intended startup source. The remote's HEAD points at competitor.
    git(&producer, &["checkout", "-b", "competitor"]).await;
    foundry_sdk::files::write(producer.join("content"), "competitor").unwrap();
    git(&producer, &["commit", "-am", "competing commit"]).await;
    let competitor = git(&producer, &["rev-parse", "HEAD"]).await;
    git(&producer, &["push", "origin", "competitor"]).await;
    git(&remote, &["symbolic-ref", "HEAD", "refs/heads/competitor"]).await;
    // The preserved work touches its own file, so a continuation replays it
    // onto the moved trunk cleanly (startup rebases a continuation onto trunk).
    git(&producer, &["checkout", "-b", "preserved", &base]).await;
    foundry_sdk::files::write(producer.join("preserved-work"), "preserved").unwrap();
    git(&producer, &["add", "preserved-work"]).await;
    git(&producer, &["commit", "-m", "preserved commit"]).await;
    let preserved = git(&producer, &["rev-parse", "HEAD"]).await;
    git(&producer, &["push", "origin", "preserved"]).await;
    let bundle = root.join("preserved.bundle");
    git(&producer, &["bundle", "create", bundle.to_str().unwrap(), "preserved"]).await;
    git(&producer, &["checkout", "main"]).await;
    foundry_sdk::files::write(producer.join("content"), "new trunk").unwrap();
    git(&producer, &["commit", "-am", "new trunk"]).await;
    let trunk = git(&producer, &["rev-parse", "HEAD"]).await;
    git(&producer, &["tag", "-a", "remote-only", "-m", "remote annotated object"]).await;
    git(&producer, &["tag", "-a", "divergent", "-m", "remote divergent object"]).await;
    git(&producer, &["push", "origin", "main", "--tags"]).await;
    for oid in [&base, &competitor, &preserved, &trunk] {
        assert_eq!(oid.len(), 40);
    }
    assert_ne!(competitor, trunk);
    assert_ne!(competitor, preserved);
    assert_ne!(trunk, preserved);
    git(&checkout, &["update-ref", "refs/remotes/origin/stale", &base]).await;
    git(&checkout, &["update-ref", "refs/remotes/origin/competitor", &base]).await;
    // A configured tracking refresh must change competitor, but retain stale.
    assert_eq!(git(&checkout, &["rev-parse", "refs/remotes/origin/competitor"]).await, base);
    foundry_sdk::files::write(checkout.join("content"), "dirty checkout retained").unwrap();
    foundry_sdk::files::create_dir(root.join("events")).unwrap();
    foundry_sdk::files::write(root.join("events/prior.jsonl"), b"prior event bytes\n").unwrap();
    Fixture {
        checkout,
        base,
        competitor,
        preserved,
        trunk,
        tags,
    }
}

async fn scenario(mode: &str) {
    let root = PathBuf::from(std::env::var("RECONCILE_FIXTURE_ROOT").unwrap());
    let Fixture {
        checkout,
        base,
        competitor,
        preserved,
        trunk,
        tags,
    } = fixture(&root).await;
    let bundle = root.join("preserved.bundle");
    let registry = registry_with_project("regression", checkout.to_str().unwrap());
    let entry = registry.read().unwrap().projects[0].clone();
    let shell = InterleavedShell {
        reconciler: ReconcileWork::new(
            registry,
            root.join("ledger.json"),
            root.join("worktrees"),
            root.join("events"),
            root.join("digest"),
        ),
        root: root.clone(),
        snapshots: Mutex::new(None),
    };
    let bundle_ref = format!("bundle:{}", bundle.display());
    let continuation = match mode {
        "fresh" => None,
        "remote" => Some("preserved"),
        "bundle" => Some(bundle_ref.as_str()),
        _ => unreachable!(),
    };
    let workspace = crate::blocks::task_workspace::prepare_task_workspace(
        &shell,
        &root.join("worktrees"),
        &entry,
        mode,
        continuation,
    )
    .await
    .unwrap();
    let head = git(&workspace.path, &["rev-parse", "HEAD"]).await;
    let branch = git(&checkout, &["rev-parse", &format!("refs/heads/{}", workspace.branch)]).await;
    println!(
        "mode={mode} base={base} competitor={competitor} preserved={preserved} trunk={trunk} HEAD={head} branch={branch}"
    );

    let (before, after) = shell.snapshots.into_inner().unwrap().unwrap();
    assert_eq!(before.tags, tags);
    println!(
        "FETCH_HEAD before={:?} after={:?}\ntags before={:#?} after={:#?}",
        String::from_utf8_lossy(&before.fetch_head),
        String::from_utf8_lossy(&after.fetch_head),
        before.tags,
        after.tags
    );
    assert_eq!(
        git(
            &checkout,
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                "refs/remotes/origin"
            ]
        )
        .await,
        format!(
            "refs/remotes/origin/competitor {competitor}\nrefs/remotes/origin/main {trunk}\nrefs/remotes/origin/preserved {preserved}\nrefs/remotes/origin/stale {base}"
        )
    );
    assert!(!root.join("ledger.json").present());
    // A fresh task starts on trunk; a continuation starts on the preserved
    // commit replayed onto trunk, the preservation ref itself untouched.
    let started_on_trunk = if mode == "fresh" {
        head == trunk
    } else {
        git(&workspace.path, &["rev-parse", "HEAD^"]).await == trunk
            && git(&workspace.path, &["log", "-1", "--format=%s"]).await == "preserved commit"
            && head != preserved
    };
    assert!(
        started_on_trunk && branch == head && before == after,
        "reconciliation changed exact startup heads, FETCH_HEAD, tags or protected evidence"
    );
    assert_eq!(workspace.base.trunk, trunk);
    assert_eq!(workspace.base.commit, head);
}

async fn isolated(mode: &str, name: &str) {
    if std::env::var("RECONCILE_FIXTURE_ROOT").is_ok() {
        scenario(mode).await;
        return;
    }
    let mut failures = Vec::new();
    for profile in ["default", "global", "origin", "no-tags"] {
        let root = tempfile::tempdir().unwrap();
        let global = root.path().join("gitconfig");
        foundry_sdk::files::write(&global, "").unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env("RECONCILE_FIXTURE_ROOT", root.path())
            .env("RECONCILE_GIT_PROFILE", profile)
            .env("GIT_CONFIG_GLOBAL", global)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env("FOUNDRY_WORKTREES_DIR", root.path().join("worktrees"))
            .output()
            .await
            .unwrap();
        println!("{}", String::from_utf8_lossy(&output.stdout));
        if !output.status.success() {
            failures.push(format!(
                "mode={mode} profile={profile}: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[tokio::test]
#[ignore = "integration: real git under hostile configuration"]
async fn reconciliation_preserves_fresh_startup() {
    isolated("fresh", "blocks::work_reconcile::tests::reconciliation_preserves_fresh_startup")
        .await;
}

#[tokio::test]
#[ignore = "integration: real git under hostile configuration"]
async fn reconciliation_preserves_remote_continuation() {
    isolated(
        "remote",
        "blocks::work_reconcile::tests::reconciliation_preserves_remote_continuation",
    )
    .await;
}

#[tokio::test]
#[ignore = "integration: real git under hostile configuration"]
async fn reconciliation_preserves_bundle_continuation() {
    isolated(
        "bundle",
        "blocks::work_reconcile::tests::reconciliation_preserves_bundle_continuation",
    )
    .await;
}

/// Git in memory whose clock starts ten minutes ago: its commits are young,
/// and older than an item started now.
fn in_memory_git() -> Arc<MemoryGit> {
    MemoryGit::starting_at(foundry_sdk::time::UtcDateTime::now().timestamp() - 600)
}

/// Inventory runs between a task's own fetch and its use of `FETCH_HEAD`, in a
/// checkout whose configuration may prune or fetch tags. These flags are what
/// leaves that task's evidence alone; the ignored startup tests above show
/// real Git honouring them under hostile configuration.
#[tokio::test]
async fn the_inventory_fetch_writes_no_fetch_head_and_neither_prunes_nor_takes_tags() {
    let root = MemoryDir::new();
    let git = in_memory_git();
    let (checkout, _, _) = trunk_fixture(&git, root.path(), false, false);

    reconcile_unowned(&git, root.path(), &checkout, serde_json::json!({})).await;

    let commands = git.invocations();
    let fetches: Vec<_> = commands.iter().filter(|c| c.args[0] == "fetch").collect();
    assert_eq!(fetches.len(), 1);
    for flag in [
        "--no-write-fetch-head",
        "--no-prune",
        "--no-prune-tags",
        "--no-tags",
    ] {
        assert!(fetches[0].args.iter().any(|arg| arg == flag), "{flag}: {:?}", fetches[0].args);
    }
    // Observing a checkout must not refresh its index.
    let no_locks = ("GIT_OPTIONAL_LOCKS".to_string(), "0".to_string());
    let status = commands.iter().find(|c| c.args[0] == "status").unwrap();
    assert!(status.env.contains(&no_locks));
}

async fn assert_supersession_uses_either_trunk(local_ahead: bool) {
    use foundry_sdk::work_item::{WorkItemState, WorkItemStore};

    for (patch_equivalent, missing_origin) in [(false, false), (true, false), (false, true)] {
        let root = MemoryDir::new();
        let git = in_memory_git();
        let (checkout, base, current) =
            trunk_fixture(&git, root.path(), local_ahead, patch_equivalent);
        if missing_origin {
            // Retain a stale tracking trunk that would falsely prove landing.
            git.git(&checkout, &["fetch", "origin"]);
            git.git(&checkout, &["update-ref", "refs/remotes/origin/main", &current]);
            git.git(&root.path().join("remote.git"), &["update-ref", "-d", "refs/heads/main"]);
            git.git(&checkout, &["config", "remote.origin.prune", "true"]);
        }
        let ledger = root.path().join("ledger.json");
        let item = open_item(
            "wi_preserved",
            WorkItemState::Preserved,
            foundry_sdk::time::UtcDateTime::now(),
            Some("foundry-task/preserved"),
        );
        WorkItemStore {
            version: 1,
            items: vec![item.clone()],
        }
        .save(&ledger)
        .unwrap();
        let block = ReconcileWork::new(
            registry_with_project("regression", checkout.to_str().unwrap()),
            ledger.clone(),
            root.path().join("worktrees"),
            root.path().join("events"),
            root.path().join("digest"),
        )
        .with_shell(git.clone());
        let result = block
            .execute(&make_trigger(
                foundry_sdk::event::EventType::WorkReconcileStarted,
                "system",
                serde_json::json!({}),
            ))
            .await
            .unwrap();
        let report: WorkReconcileCompletedPayload =
            result.events.last().unwrap().parse_payload().unwrap();
        if missing_origin {
            assert_missing_origin(&git, &report, &checkout, &ledger, &item, &current, local_ahead);
            continue;
        }
        assert!(report.success, "{:?}", report.errors);
        assert_eq!(report.settled_ids, vec![item.id.clone()]);
        let landed = WorkItemStore::load(&ledger).unwrap();
        assert_eq!(landed.items[0].state, WorkItemState::Landed);
        assert_remote_branch_deleted(&landed.items[0]);
        assert_eq!(
            landed.items[0].disposition.as_ref().unwrap().landed_commit.as_deref(),
            Some(current.as_str())
        );
        let proving_trunk = if local_ahead {
            "registered trunk refs/heads/main"
        } else {
            "origin trunk refs/remotes/origin/main"
        };
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.identity == item.id && f.detail.contains(proving_trunk))
        );
        assert!(report.findings.iter().any(|f| f.identity.ends_with("foundry-task/orphan")
            && f.detail.contains(proving_trunk)
            && f.detail.contains(if patch_equivalent {
                "patch-equivalent"
            } else {
                "ancestor"
            })));
        assert!(report.findings.iter().any(|f| f.detail.contains("trunks differ:")
            && f.detail.contains(&base)
            && f.detail.contains(&current)));
        assert_eq!(
            git.git(&checkout, &["rev-parse", "main"]),
            if local_ahead { current } else { base }
        );
    }
}

fn assert_remote_branch_deleted(item: &foundry_sdk::work_item::WorkItem) {
    assert!(
        item.disposition
            .as_ref()
            .unwrap()
            .branch_cleanup
            .iter()
            .any(|r| r.remote && r.deleted)
    );
}

fn assert_missing_origin(
    git: &MemoryGit,
    report: &WorkReconcileCompletedPayload,
    checkout: &Path,
    ledger: &Path,
    item: &foundry_sdk::work_item::WorkItem,
    current: &str,
    local_ahead: bool,
) {
    use foundry_sdk::work_item::{WorkItemState, WorkItemStore};

    assert!(report.errors.iter().any(|error| error.contains("not observed by this fetch")));
    assert_eq!(git.git(checkout, &["rev-parse", "refs/remotes/origin/main"]), current);
    let stored = WorkItemStore::load(ledger).unwrap();
    if local_ahead {
        assert_eq!(report.settled_ids, vec![item.id.clone()]);
        assert_eq!(stored.items[0].state, WorkItemState::Landed);
        assert!(report.findings.iter().any(|finding| {
            finding.identity == item.id
                && finding.detail.contains("registered trunk refs/heads/main")
        }));
    } else {
        assert!(
            report.settled_ids.is_empty(),
            "expected `report.settled_ids` to be empty: {:?}",
            report.settled_ids
        );
        assert_eq!(stored.items[0].state, WorkItemState::Preserved);
    }
}

#[tokio::test]
async fn reconciliation_proves_supersession_with_stale_local_trunk() {
    assert_supersession_uses_either_trunk(false).await;
}

#[tokio::test]
async fn reconciliation_proves_supersession_with_local_trunk_ahead_of_origin() {
    assert_supersession_uses_either_trunk(true).await;
}

fn trunk_fixture(
    git: &MemoryGit,
    root: &Path,
    local_ahead: bool,
    patch_equivalent: bool,
) -> (PathBuf, String, String) {
    let remote = root.join("remote.git");
    let producer = root.join("producer");
    let clone = root.join("clone");
    git.git(root, &["init", "--bare", remote.to_str().unwrap()]);
    git.git(root, &["init", "-b", "main", producer.to_str().unwrap()]);
    git.git(&producer, &["config", "user.name", "Regression"]);
    git.git(&producer, &["config", "user.email", "regression@example.test"]);
    foundry_sdk::files::write(producer.join("base"), "base").unwrap();
    git.git(&producer, &["add", "base"]);
    git.git(&producer, &["commit", "-m", "base"]);
    let base = git.git(&producer, &["rev-parse", "HEAD"]);
    git.git(&producer, &["remote", "add", "origin", remote.to_str().unwrap()]);
    git.git(&producer, &["push", "origin", "main"]);
    git.git(
        root,
        &[
            "clone",
            "--branch",
            "main",
            remote.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
    );
    git.git(&producer, &["checkout", "-b", "foundry-task/preserved"]);
    foundry_sdk::files::write(producer.join("work"), "deliverable").unwrap();
    git.git(&producer, &["add", "work"]);
    git.git(&producer, &["commit", "-m", "preserved work"]);
    let preserved = git.git(&producer, &["rev-parse", "HEAD"]);
    git.git(&producer, &["branch", "foundry-task/orphan"]);
    git.git(&producer, &["checkout", "main"]);
    if patch_equivalent {
        git.git(&producer, &["cherry-pick", "--no-commit", &preserved]);
        git.git(&producer, &["commit", "-m", "equivalent work"]);
    } else {
        git.git(&producer, &["merge", "--ff-only", &preserved]);
    }
    let current = git.git(&producer, &["rev-parse", "main"]);
    if patch_equivalent {
        assert_ne!(current, preserved);
    }
    git.git(
        &producer,
        &[
            "push",
            "origin",
            "foundry-task/preserved",
            "foundry-task/orphan",
        ],
    );
    let checkout = if local_ahead {
        producer
    } else {
        git.git(&producer, &["push", "origin", "main"]);
        clone
    };
    (checkout, base, current)
}

/// Preserved work on `foundry-task/preserved` (two commits) that reached
/// trunk either by fast-forward or as one squashed commit, followed by an
/// unrelated trunk commit. `foundry-task/no-commits` stays at the base, as a
/// run that blocked or failed before committing leaves it.
fn open_items_fixture(git: &MemoryGit, root: &Path, squashed: bool) -> (PathBuf, String) {
    let remote = root.join("remote.git");
    let checkout = root.join("checkout");
    git.git(root, &["init", "--bare", remote.to_str().unwrap()]);
    git.git(root, &["init", "-b", "main", checkout.to_str().unwrap()]);
    git.git(&checkout, &["config", "user.name", "Regression"]);
    git.git(&checkout, &["config", "user.email", "regression@example.test"]);
    git.git(&checkout, &["remote", "add", "origin", remote.to_str().unwrap()]);
    let commit = |files: &[(&str, &str)], message: &str| {
        for (name, content) in files {
            foundry_sdk::files::write(checkout.join(name), content).unwrap();
        }
        git.git(&checkout, &["add", "--all"]);
        git.git(&checkout, &["commit", "-m", message]);
    };
    commit(&[("app.txt", "one\ntwo\n")], "base");
    git.git(&checkout, &["branch", "foundry-task/no-commits"]);
    git.git(&checkout, &["checkout", "-b", "foundry-task/preserved"]);
    commit(&[("app.txt", "ONE\ntwo\n")], "first half");
    commit(&[("added.txt", "new\n")], "second half");
    git.git(&checkout, &["checkout", "main"]);
    if squashed {
        commit(&[("app.txt", "ONE\ntwo\n"), ("added.txt", "new\n")], "squashed");
    } else {
        git.git(&checkout, &["merge", "--ff-only", "foundry-task/preserved"]);
    }
    commit(&[("later.txt", "unrelated\n")], "later cycle");
    git.git(
        &checkout,
        &[
            "push",
            "origin",
            "main",
            "foundry-task/preserved",
            "foundry-task/no-commits",
        ],
    );
    let trunk = git.git(&checkout, &["rev-parse", "main"]);
    (checkout, trunk)
}

fn open_item(
    id: &str,
    state: foundry_sdk::work_item::WorkItemState,
    started: foundry_sdk::time::UtcDateTime,
    reference: Option<&str>,
) -> foundry_sdk::work_item::WorkItem {
    use foundry_sdk::work_item::{WorkDisposition, WorkItem, WorkItemKind, WorkItemSpec, WorkLane};

    let mut item = WorkItem::submitted(
        WorkItemSpec {
            project: "regression".into(),
            objective: "preserved deliverable".into(),
            kind: WorkItemKind::Task,
            lane: WorkLane::Interactive,
            origin: "regression".into(),
            trace_id: None,
        },
        started,
    );
    item.id = id.into();
    item.state = state;
    item.started_at = Some(started);
    item.settled_at = Some(started);
    item.disposition = reference.map(|reference| WorkDisposition {
        task_branch: None,
        branch_cleanup: Vec::new(),
        verdict: None,
        landed_commit: None,
        preservation_ref: Some(reference.into()),
        worktree: None,
        worktree_removed: None,
    });
    item
}

async fn assert_open_items_settle_when_superseded(squashed: bool) {
    use foundry_sdk::work_item::{WorkItemState, WorkItemStore};

    let root = MemoryDir::new();
    let git = in_memory_git();
    let (checkout, trunk) = open_items_fixture(&git, root.path(), squashed);
    let earlier =
        foundry_sdk::time::UtcDateTime::now() - foundry_sdk::time::SignedDuration::from_hours(1);
    let now = foundry_sdk::time::UtcDateTime::now();
    let reference = Some("foundry-task/preserved");
    let settling = [
        open_item("wi_preserved", WorkItemState::Preserved, earlier, reference),
        open_item("wi_needs_decision", WorkItemState::NeedsDecision, earlier, reference),
        open_item("wi_failed", WorkItemState::Failed, earlier, reference),
    ];
    let mut cancelled =
        open_item("wi_owner_cancelled", WorkItemState::Preserved, earlier, reference);
    cancelled.settle_cancelled("owner stopped", cancelled.disposition.clone(), earlier);
    // Started after its branch's tip was committed: it made no commits.
    let blocked = open_item(
        "wi_blocked_without_commits",
        WorkItemState::NeedsDecision,
        now,
        Some("foundry-task/no-commits"),
    );
    // Dependency-blocked before it ever ran: nothing preserved, not broken.
    let unrun = open_item("wi_never_ran", WorkItemState::NeedsDecision, earlier, None);
    // A follow-up holds an obligation, not work on a ref: nothing to prove.
    let follow_up = foundry_sdk::work_item::FollowUp {
        of: "wi_landed_parent".into(),
        commit: Some(trunk.clone()),
        obligation: foundry_sdk::work_item::FollowUpObligation::Remainder {
            gaps: vec!["one gap".into()],
        },
    }
    .into_item(&open_item("wi_landed_parent", WorkItemState::Landed, earlier, None), earlier);
    let ledger = root.path().join("ledger.json");
    let mut items = settling.to_vec();
    items.extend([
        cancelled.clone(),
        blocked.clone(),
        unrun.clone(),
        follow_up.clone(),
    ]);
    WorkItemStore { version: 1, items }.save(&ledger).unwrap();
    let block = ReconcileWork::new(
        registry_with_project("regression", checkout.to_str().unwrap()),
        ledger.clone(),
        root.path().join("worktrees"),
        root.path().join("events"),
        root.path().join("digest"),
    )
    .with_shell(git.clone());

    let result = block
        .execute(&make_trigger(
            foundry_sdk::event::EventType::WorkReconcileStarted,
            "system",
            serde_json::json!({}),
        ))
        .await
        .unwrap();

    let report: WorkReconcileCompletedPayload =
        result.events.last().unwrap().parse_payload().unwrap();
    assert!(report.success, "{:?}", report.errors);
    let mut settled = report.settled_ids.clone();
    settled.sort();
    assert_eq!(settled, vec!["wi_failed", "wi_needs_decision", "wi_preserved"]);
    let proof = if squashed {
        "(content containment)"
    } else {
        "(ancestry)"
    };
    let store = WorkItemStore::load(&ledger).unwrap();
    for item in &settling {
        let landed = store.find(&item.id).unwrap();
        assert_eq!(landed.state, WorkItemState::Landed, "{}", item.id);
        assert_eq!(landed.reason, format!("superseded by {trunk}"));
        assert_eq!(
            landed.disposition.as_ref().unwrap().landed_commit.as_deref(),
            Some(trunk.as_str())
        );
        assert!(report.findings.iter().any(|f| f.identity == item.id
            && f.category == "informational"
            && f.detail.contains(proof)));
    }
    assert_eq!(store.find(&cancelled.id), Some(&cancelled));
    assert_eq!(store.find(&blocked.id), Some(&blocked));
    assert_eq!(store.find(&unrun.id), Some(&unrun));
    assert_eq!(store.find(&follow_up.id), Some(&follow_up), "a follow-up is left alone");
    assert!(report.findings.iter().any(|f| f.identity == blocked.id
        && f.category == "unresolved"
        && f.detail.contains("no commit made after the item started")));
    assert!(!report.findings.iter().any(|f| f.identity == unrun.id
        || f.identity == cancelled.id
        || f.identity == follow_up.id));
    assert_eq!(report.broken_items, 0);
}

#[tokio::test]
async fn reconciliation_settles_every_open_item_whose_work_reached_trunk() {
    assert_open_items_settle_when_superseded(false).await;
}

#[tokio::test]
async fn reconciliation_settles_open_items_whose_work_was_squashed_into_trunk() {
    assert_open_items_settle_when_superseded(true).await;
}

#[test]
fn a_proof_never_settles_an_item_that_changed_after_inspection() {
    use foundry_sdk::work_item::{WorkItemState, WorkItemStore};

    let root = foundry_sdk::test_support::MemoryDir::new();
    let ledger = root.path().join("ledger.json");
    let earlier =
        foundry_sdk::time::UtcDateTime::now() - foundry_sdk::time::SignedDuration::from_hours(1);
    let reference = Some("foundry-task/preserved");
    let inspected = [
        open_item("wi_closed", WorkItemState::NeedsDecision, earlier, reference),
        open_item("wi_edited", WorkItemState::Failed, earlier, reference),
        open_item("wi_unchanged", WorkItemState::Failed, earlier, reference),
    ];
    let mut current = inspected.to_vec();
    let disposition = current[0].disposition.clone();
    current[0].settle_cancelled("owner closed", disposition, earlier);
    current[1].reason = "a later writer's reason".into();
    WorkItemStore {
        version: 1,
        items: current.clone(),
    }
    .save(&ledger)
    .unwrap();
    let verified: Vec<_> = inspected
        .iter()
        .map(|item| (item.clone(), "trunk-commit".to_string()))
        .collect();

    let settled = super::apply_verified(&ledger, &verified).unwrap();

    assert_eq!(
        settled.iter().map(|item| item.id.as_str()).collect::<Vec<_>>(),
        vec!["wi_unchanged"]
    );
    let store = WorkItemStore::load(&ledger).unwrap();
    assert_eq!(store.find("wi_closed"), Some(&current[0]));
    assert_eq!(store.find("wi_edited"), Some(&current[1]));
    assert_eq!(store.find("wi_unchanged").unwrap().state, WorkItemState::Landed);
}

#[test]
fn a_superseded_item_also_settles_what_it_resumed_and_continued() {
    use foundry_sdk::work_item::{WorkItemState, WorkItemStore};

    let root = foundry_sdk::test_support::MemoryDir::new();
    let ledger = root.path().join("ledger.json");
    let earlier =
        foundry_sdk::time::UtcDateTime::now() - foundry_sdk::time::SignedDuration::from_hours(1);
    let reference = Some("foundry-task/preserved");
    let original = open_item("wi_original", WorkItemState::NeedsDecision, earlier, None);
    let parent = open_item("wi_parent", WorkItemState::Preserved, earlier, reference);
    let mut child = open_item("wi_child", WorkItemState::Failed, earlier, reference);
    child.resumes = Some("wi_parent".into());
    let mut follow_up = open_item("wi_follow_up", WorkItemState::Preserved, earlier, reference);
    follow_up.continues = vec!["wi_original".into()];
    follow_up.settle_cancelled("owner closed", follow_up.disposition.clone(), earlier);
    WorkItemStore {
        version: 1,
        items: vec![original, parent, child.clone(), follow_up.clone()],
    }
    .save(&ledger)
    .unwrap();

    let settled = super::apply_verified(&ledger, &[(child, "trunk-commit".to_string())]).unwrap();

    assert_eq!(
        settled.iter().map(|item| item.id.as_str()).collect::<Vec<_>>(),
        vec!["wi_child", "wi_parent"]
    );
    let store = WorkItemStore::load(&ledger).unwrap();
    let parent = store.find("wi_parent").unwrap();
    assert_eq!(parent.state, WorkItemState::Landed);
    assert_eq!(parent.reason, "resumed work landed");
    assert_eq!(
        parent.disposition.as_ref().unwrap().landed_commit.as_deref(),
        Some("trunk-commit")
    );
    assert_eq!(
        store.find("wi_original").unwrap().state,
        WorkItemState::NeedsDecision,
        "only a cancelled item names it, and nothing settles through a cancelled item"
    );
    assert_eq!(store.find("wi_follow_up"), Some(&follow_up));
}

#[test]
fn a_superseded_follow_up_settles_the_items_it_continues() {
    use foundry_sdk::work_item::{WorkItemState, WorkItemStore};

    let root = foundry_sdk::test_support::MemoryDir::new();
    let ledger = root.path().join("ledger.json");
    let earlier =
        foundry_sdk::time::UtcDateTime::now() - foundry_sdk::time::SignedDuration::from_hours(1);
    let reference = Some("foundry-task/preserved");
    let original = open_item("wi_original", WorkItemState::Failed, earlier, None);
    let mut follow_up = open_item("wi_follow_up", WorkItemState::Preserved, earlier, reference);
    follow_up.continues = vec!["wi_original".into()];
    WorkItemStore {
        version: 1,
        items: vec![original, follow_up.clone()],
    }
    .save(&ledger)
    .unwrap();

    let settled =
        super::apply_verified(&ledger, &[(follow_up, "trunk-commit".to_string())]).unwrap();

    assert_eq!(
        settled.iter().map(|item| item.id.as_str()).collect::<Vec<_>>(),
        vec!["wi_follow_up", "wi_original"]
    );
    let store = WorkItemStore::load(&ledger).unwrap();
    let original = store.find("wi_original").unwrap();
    assert_eq!(original.state, WorkItemState::Landed);
    assert_eq!(original.reason, "superseded by trunk-commit via wi_follow_up");
    assert_eq!(
        original.disposition.as_ref().unwrap().landed_commit.as_deref(),
        Some("trunk-commit")
    );
}

/// Reconcile `checkout` against an empty ledger with the given started payload.
async fn reconcile_unowned(
    git: &Arc<MemoryGit>,
    root: &Path,
    checkout: &Path,
    payload: serde_json::Value,
) -> WorkReconcileCompletedPayload {
    let ledger = root.join("ledger.json");
    foundry_sdk::work_item::WorkItemStore {
        version: 1,
        items: Vec::new(),
    }
    .save(&ledger)
    .unwrap();
    let block = ReconcileWork::new(
        registry_with_project("regression", checkout.to_str().unwrap()),
        ledger,
        root.join("worktrees"),
        root.join("events"),
        root.join("digest"),
    )
    .with_shell(git.clone());
    let trigger =
        make_trigger(foundry_sdk::event::EventType::WorkReconcileStarted, "system", payload);
    let result = block.execute(&trigger).await.unwrap();
    result.events.last().unwrap().parse_payload().unwrap()
}

fn on_origin(git: &MemoryGit, root: &Path, branch: &str) -> bool {
    let remote = root.join("remote.git");
    !git.git(&remote, &["for-each-ref", &format!("refs/heads/{branch}")]).is_empty()
}

#[tokio::test]
async fn pruning_deletes_only_orphan_branches_origins_trunk_contains() {
    // A current checkout proves containment with its local trunk first; pruning
    // must still establish that origin's trunk holds the work.
    for (patch_equivalent, local_current) in [(false, false), (true, false), (false, true)] {
        let root = MemoryDir::new();
        let git = in_memory_git();
        let root = root.path();
        let (checkout, _, _) = trunk_fixture(&git, root, false, patch_equivalent);
        if local_current {
            git.git(&checkout, &["pull", "-q", "--ff-only", "origin", "main"]);
        }
        // Work origin's trunk never received, pushed from another clone.
        let producer = root.join("producer");
        git.git(&producer, &["checkout", "-b", "foundry-task/unlanded", "main"]);
        foundry_sdk::files::write(producer.join("unlanded"), "not on trunk").unwrap();
        git.git(&producer, &["add", "unlanded"]);
        git.git(&producer, &["commit", "-m", "unlanded work"]);
        git.git(&producer, &["push", "origin", "foundry-task/unlanded"]);
        // Without the request, and on a scheduled run, orphans are only reported.
        for payload in [
            serde_json::json!({}),
            serde_json::json!({"prune_branches": false}),
        ] {
            let report = reconcile_unowned(&git, root, &checkout, payload).await;
            assert!(report.success, "{:?}", report.errors);
            assert!(report.findings.iter().all(|f| f.category != "pruned_branch"));
            for branch in ["foundry-task/orphan", "foundry-task/unlanded"] {
                assert!(on_origin(&git, root, branch), "{branch} kept without a request");
            }
        }

        let report =
            reconcile_unowned(&git, root, &checkout, serde_json::json!({"prune_branches": true}))
                .await;
        assert!(report.success, "{:?}", report.errors);
        let pruned: Vec<_> = report
            .findings
            .iter()
            .filter(|f| f.category == "pruned_branch")
            .map(|f| f.identity.as_str())
            .collect();
        // `foundry-task/preserved` points at the same contained commit.
        assert_eq!(
            pruned,
            vec![
                "refs/remotes/origin/foundry-task/orphan",
                "refs/remotes/origin/foundry-task/preserved"
            ],
            "patch_equivalent={patch_equivalent} local_current={local_current}"
        );
        assert!(!on_origin(&git, root, "foundry-task/orphan"));
        assert!(!on_origin(&git, root, "foundry-task/preserved"));
        assert!(on_origin(&git, root, "foundry-task/unlanded"), "unlanded work is never pruned");
        assert!(report.findings.iter().any(|f| f.category == "orphan_branch"
            && f.identity == "refs/remotes/origin/foundry-task/unlanded"));
        assert_eq!(report.orphan_branches, 1);
        assert!(report.markdown.contains("pruned branches: 2"));
    }
}

/// Set the modification time of `path` and its immediate entries.
fn stamp(path: &Path, modified: SystemTime) {
    let entries = foundry_sdk::files::read_dir(path).unwrap().map(|entry| entry.unwrap().path());
    for path in entries.collect::<Vec<_>>().into_iter().chain([path.to_path_buf()]) {
        foundry_sdk::test_support::set_modified(&path, modified).unwrap();
    }
}

fn has_ref(git: &MemoryGit, checkout: &Path, reference: &str) -> bool {
    git.succeeds(checkout, &["rev-parse", "--verify", "--quiet", reference])
}

/// A checkout with aged, young, held and non-Foundry branches, an aged
/// orphan worktree and a young one. Returns the checkout and both worktrees.
fn sweep_fixture(git: &MemoryGit, root: &Path) -> (PathBuf, PathBuf, PathBuf) {
    const OLD: &str = "2020-01-01T00:00:00Z";
    let remote = root.join("remote.git");
    let checkout = root.join("checkout");
    git.git(root, &["init", "--bare", remote.to_str().unwrap()]);
    git.git(root, &["init", "-b", "main", checkout.to_str().unwrap()]);
    git.git(&checkout, &["config", "user.name", "Regression"]);
    git.git(&checkout, &["config", "user.email", "regression@example.test"]);
    git.git(&checkout, &["remote", "add", "origin", remote.to_str().unwrap()]);
    foundry_sdk::files::write(checkout.join("app.txt"), "base\n").unwrap();
    git.git(&checkout, &["add", "app.txt"]);
    git.git_at(&checkout, Some(OLD), &["commit", "-m", "base"]);
    // Unlanded work on each branch: the sweep needs no trunk proof.
    for branch in ["foundry-task/aged", "foundry-task/held", "feature/old"] {
        git.git_at(&checkout, Some(OLD), &["checkout", "-q", "-b", branch, "main"]);
        foundry_sdk::files::write(checkout.join(branch.replace('/', "-")), branch).unwrap();
        git.git(&checkout, &["add", "--all"]);
        git.git_at(&checkout, Some(OLD), &["commit", "-m", branch]);
        git.git_at(&checkout, Some(OLD), &["checkout", "-q", "main"]);
    }
    git.git(&checkout, &["checkout", "-q", "-b", "foundry-task/young", "main"]);
    foundry_sdk::files::write(checkout.join("young"), "young").unwrap();
    git.git(&checkout, &["add", "young"]);
    git.git(&checkout, &["commit", "-m", "young"]);
    git.git(&checkout, &["checkout", "-q", "main"]);
    git.git_at(
        &checkout,
        Some(OLD),
        &[
            "push",
            "-q",
            "origin",
            "main",
            "foundry-task/aged",
            "foundry-task/held",
            "foundry-task/young",
            "feature/old",
        ],
    );
    // A tracking ref whose origin branch was deleted long ago.
    git.git_at(
        &checkout,
        Some(OLD),
        &[
            "update-ref",
            "refs/remotes/origin/foundry-task/gone",
            "main",
        ],
    );
    let worktrees = root.join("worktrees");
    let aged_tree = worktrees.join("regression").join("aged");
    foundry_sdk::files::create_dir_all(aged_tree.parent().unwrap()).unwrap();
    git.git(
        &checkout,
        &[
            "worktree",
            "add",
            "-q",
            aged_tree.to_str().unwrap(),
            "foundry-task/aged",
        ],
    );
    foundry_sdk::files::write(aged_tree.join("scratch"), "left by a crashed run").unwrap();
    stamp(&aged_tree, SystemTime::UNIX_EPOCH);
    let young_tree = worktrees.join("regression").join("young");
    foundry_sdk::files::create_dir_all(&young_tree).unwrap();
    foundry_sdk::files::write(young_tree.join("scratch"), "a run that just started").unwrap();
    stamp(&young_tree, SystemTime::now());

    (checkout, aged_tree, young_tree)
}

const SWEEP_AFTER: Option<Duration> = Some(Duration::from_hours(7 * 24));

fn record(root: &Path, items: Vec<foundry_sdk::work_item::WorkItem>) {
    foundry_sdk::work_item::WorkItemStore { version: 1, items }
        .save(&root.join("ledger.json"))
        .unwrap();
}

/// Reconcile `checkout` against the recorded ledger with this sweep age.
async fn sweep(
    git: &Arc<MemoryGit>,
    root: &Path,
    checkout: &Path,
    sweep_after: Option<Duration>,
) -> WorkReconcileCompletedPayload {
    let block = ReconcileWork::new(
        registry_with_project("regression", checkout.to_str().unwrap()),
        root.join("ledger.json"),
        root.join("worktrees"),
        root.join("events"),
        root.join("digest"),
    )
    .with_shell(git.clone())
    .with_sweep_after(sweep_after);
    let trigger = make_trigger(
        foundry_sdk::event::EventType::WorkReconcileStarted,
        "system",
        serde_json::json!({}),
    );
    let result = block.execute(&trigger).await.unwrap();
    let report: WorkReconcileCompletedPayload =
        result.events.last().unwrap().parse_payload().unwrap();
    assert!(report.success, "{:?}", report.errors);
    report
}

fn swept(report: &WorkReconcileCompletedPayload) -> Vec<String> {
    report
        .findings
        .iter()
        .filter(|f| f.category.starts_with("swept_"))
        .map(|f| f.identity.clone())
        .collect()
}

/// A running item with no recorded worktree always stands the sweep down.
/// Only a kind that should have a worktree is a finding of its own.
async fn assert_running_items_without_a_worktree_stand_the_sweep_down(
    git: &Arc<MemoryGit>,
    root: &Path,
    checkout: &Path,
    queued: &foundry_sdk::work_item::WorkItem,
) {
    use foundry_sdk::work_item::WorkItemKind;

    for (kind, reported) in [
        (WorkItemKind::Task, true),
        (WorkItemKind::CampaignCycle, true),
        (WorkItemKind::MajorUpgrade, true),
        (WorkItemKind::Maintenance, false),
        (WorkItemKind::Workflow, false),
        (WorkItemKind::Release, false),
        (WorkItemKind::Remediation, false),
    ] {
        let mut running = open_item(
            "wi_running",
            foundry_sdk::work_item::WorkItemState::Running,
            foundry_sdk::time::UtcDateTime::now(),
            None,
        );
        running.settled_at = None;
        running.kind = kind;
        record(root, vec![queued.clone(), running]);
        let report = sweep(git, root, checkout, SWEEP_AFTER).await;
        assert!(swept(&report).is_empty(), "{kind:?}: {:?}", report.findings);
        assert_eq!(
            report.findings.iter().any(|f| f.identity == "wi_running"),
            reported,
            "{kind:?}: {:?}",
            report.findings
        );
    }
}

#[tokio::test]
async fn the_sweep_removes_only_aged_orphans_no_open_item_references() {
    let root = MemoryDir::new();
    let git = in_memory_git();
    let root = root.path();
    let (checkout, aged_tree, young_tree) = sweep_fixture(&git, root);
    // A queued item that starts from the held branch keeps it.
    let mut queued = open_item(
        "wi_queued",
        foundry_sdk::work_item::WorkItemState::Queued,
        foundry_sdk::time::UtcDateTime::now(),
        None,
    );
    queued.settled_at = None;
    queued.pending_root = Some(foundry_sdk::event::Event::new(
        foundry_sdk::event::EventType::ExecutionRequested,
        "regression".into(),
        foundry_sdk::throttle::Throttle::Full,
        serde_json::json!({ "base_ref": "foundry-task/held" }),
    ));
    record(root, vec![queued.clone()]);

    // With the sweep off, aged orphans are only reported.
    let report = sweep(&git, root, &checkout, None).await;
    assert!(swept(&report).is_empty(), "{:?}", report.findings);
    assert!(aged_tree.present());
    assert!(on_origin(&git, root, "foundry-task/aged"));

    assert_running_items_without_a_worktree_stand_the_sweep_down(&git, root, &checkout, &queued)
        .await;
    assert!(aged_tree.present());
    record(root, vec![queued]);

    let report = sweep(&git, root, &checkout, SWEEP_AFTER).await;
    assert_eq!(
        swept(&report),
        vec![
            aged_tree.display().to_string(),
            "refs/heads/foundry-task/aged".to_owned(),
            "refs/remotes/origin/foundry-task/aged".to_owned(),
            "refs/remotes/origin/foundry-task/gone".to_owned(),
        ],
        "{:#?}",
        report.findings
    );
    assert!(report.markdown.contains("swept worktrees: 1; swept branches: 3"));
    assert!(!aged_tree.present());
    assert!(!git.git(&checkout, &["worktree", "list"]).contains("aged"));
    assert!(!has_ref(&git, &checkout, "refs/heads/foundry-task/aged"));
    assert!(!on_origin(&git, root, "foundry-task/aged"));
    assert!(!has_ref(&git, &checkout, "refs/remotes/origin/foundry-task/gone"));
    // Young orphans are reported and kept.
    assert!(young_tree.present());
    assert!(has_ref(&git, &checkout, "refs/heads/foundry-task/young"));
    assert!(on_origin(&git, root, "foundry-task/young"));
    assert!(report.findings.iter().any(|f| f.category == "orphan_branch"
        && f.identity == "refs/heads/foundry-task/young"));
    // A branch an open item references is not an orphan at all.
    assert!(has_ref(&git, &checkout, "refs/heads/foundry-task/held"));
    assert!(on_origin(&git, root, "foundry-task/held"));
    assert!(report.findings.iter().all(|f| !f.identity.contains("foundry-task/held")));
    // A branch outside foundry-task/ is never touched.
    assert!(has_ref(&git, &checkout, "refs/heads/feature/old"));
    assert!(on_origin(&git, root, "feature/old"));

    // The sweep is idempotent.
    let report = sweep(&git, root, &checkout, SWEEP_AFTER).await;
    assert!(swept(&report).is_empty(), "{:?}", report.findings);
}

#[test]
fn the_sweep_age_defaults_to_seven_days_and_zero_turns_it_off() {
    let week = Some(Duration::from_hours(7 * 24));
    assert_eq!(super::parse_sweep_after(None), week);
    assert_eq!(super::parse_sweep_after(Some("not a number")), week);
    assert_eq!(super::parse_sweep_after(Some(" 2 ")), Some(Duration::from_hours(2 * 24)));
    assert_eq!(super::parse_sweep_after(Some("0")), None);
}
