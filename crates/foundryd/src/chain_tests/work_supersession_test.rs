//! Supersession through the real engine, finalizer, daemon log and Watch.
use super::*;
use foundry_sdk::files::FileProbe as _;

struct LandingAgent(Mutex<usize>);

impl AgentGateway for LandingAgent {
    fn invoke<'a>(
        &'a self,
        request: &'a AgentRequest,
    ) -> Pin<Box<dyn std::future::Future<Output = anyhow::Result<AgentResponse>> + Send + 'a>> {
        let mut calls = self.0.lock().unwrap();
        *calls += 1;
        let reply = if *calls == 1 {
            foundry_sdk::files::write(
                request.working_dir.join("new-task.txt"),
                "fresh deliverable",
            )
            .unwrap();
            "Implemented"
        } else {
            r#"```json
{"verdict":"complete"}
```"#
        };
        Box::pin(async move { Ok(AgentResponse::success(reply)) })
    }
}

#[tokio::test(start_paused = true)]
async fn actual_landing_supersedes_ancestry_and_distinct_cherry_pick_on_registered_trunk() {
    for proof in ["ancestry", "cherry"] {
        for source in ["local", "remote", "bundle"] {
            assert_supersession(proof, source).await;
        }
    }
}

fn supersession_fixture(
    git: &GitMachine,
    dir: &Path,
    proof: &str,
    source: &str,
) -> (PathBuf, WorkItem, Vec<WorkItem>, String, String) {
    let checkout = git.task_project(dir);
    let mut preserved = preserved_parent(git, &checkout);
    preserved.resumes = Some("wi_prior_parent".into());
    let preserved_hash = git.hash(&checkout, "foundry-task/preserved-work");
    if proof == "ancestry" {
        git.git(&checkout, &["merge", "--ff-only", "foundry-task/preserved-work"]);
    } else {
        git.git(&checkout, &["cherry-pick", "--no-commit", "foundry-task/preserved-work"]);
        git.git(&checkout, &["commit", "-m", "equivalent patch, distinct commit"]);
        assert_ne!(git.hash(&checkout, "HEAD"), preserved_hash);
    }
    git.git(&checkout, &["branch", "-m", "integration-trunk"]);
    git.git(&checkout, &["push", "-u", "origin", "integration-trunk"]);
    let before_landing = git.hash(&checkout, "integration-trunk");
    preserved.disposition.as_mut().unwrap().preservation_ref =
        Some(preservation_source(git, &checkout, dir, source));
    let mut untouched = Vec::new();
    let mut other_project = preserved.clone();
    other_project.id = "wi_other_project".into();
    other_project.project = "another-project".into();
    untouched.push(other_project);
    for state in [
        WorkItemState::Submitted,
        WorkItemState::Queued,
        WorkItemState::Running,
        WorkItemState::Landed,
        WorkItemState::Cancelled,
        // Open, but started after the preserved commit was made: these runs
        // committed nothing of their own, so no landing supersedes them.
        WorkItemState::Failed,
        WorkItemState::NeedsDecision,
    ] {
        let mut item = preserved.clone();
        item.id = format!("wi_{}", state.tag());
        // A queued sibling is the scheduler's to start and re-reason; a held
        // one waits exactly as seeded, which is what "untouched" needs here.
        item.state = if state == WorkItemState::Queued {
            WorkItemState::Held
        } else {
            state
        };
        item.trace_id = Some(mint_trace_id());
        untouched.push(item);
    }
    for (id, reference) in [("wi_missing", Some("absent-ref")), ("wi_no_evidence", None)] {
        let mut item = preserved.clone();
        item.id = id.into();
        item.disposition.as_mut().unwrap().preservation_ref = reference.map(str::to_string);
        untouched.push(item);
    }
    // An edited squash is similar work, but git cherry cannot prove it equivalent.
    git.git(&checkout, &["checkout", "-b", "edited-squash", "integration-trunk~1"]);
    foundry_sdk::files::write(checkout.join("preserved.txt"), "preserved change with edits")
        .unwrap();
    git.git(&checkout, &["add", "preserved.txt"]);
    git.git(&checkout, &["commit", "-m", "edited squash"]);
    let mut edited = preserved.clone();
    edited.id = "wi_edited_squash".into();
    edited.disposition.as_mut().unwrap().preservation_ref = Some("edited-squash".into());
    untouched.push(edited);
    // Independent unmatched patches must remain obligations too.
    git.git(&checkout, &["checkout", "-b", "unmatched", "integration-trunk"]);
    foundry_sdk::files::write(checkout.join("unmatched.txt"), "still owed").unwrap();
    git.git(&checkout, &["add", "unmatched.txt"]);
    git.git(&checkout, &["commit", "-m", "unmatched work"]);
    let mut unmatched = preserved.clone();
    unmatched.id = "wi_unmatched".into();
    unmatched.disposition.as_mut().unwrap().preservation_ref = Some("unmatched".into());
    untouched.push(unmatched);
    git.git(&checkout, &["checkout", "integration-trunk"]);

    (checkout, preserved, untouched, before_landing, preserved_hash)
}

fn prior_history(dir: &Path, item: &WorkItem) -> (Event, PathBuf, Vec<u8>) {
    let previous = Event::new(
        EventType::WorkItemSettled,
        item.project.clone(),
        Throttle::Full,
        Event::serialize_payload(&foundry_sdk::payload::WorkItemEventPayload::from_item(item))
            .unwrap(),
    )
    .with_trace_id(item.trace_id.clone());
    let events = dir.join("events");
    foundry_engine::event_writer::EventWriter::new(events.clone())
        .write(&previous)
        .unwrap();
    let path = events.join(format!("{}.jsonl", previous.occurred_at.format("%Y-%m")));
    let bytes = foundry_sdk::files::read(&path).unwrap();
    (previous, path, bytes)
}

/// Register `test-project` on `integration-trunk` and `another-project` on
/// its own repository, park the running sibling on the latter so it does not
/// hold the fresh task back under the per-repository pacing rule, and save
/// `items` as the ledger.
fn two_repositories(
    checkout: &Path,
    items: &mut [WorkItem],
    ledger: &Path,
) -> Arc<RwLock<Registry>> {
    let registry = test_helpers::registry_with_project("test-project", checkout.to_str().unwrap());
    {
        let mut registry = registry.write().unwrap();
        registry.projects[0].branch = "integration-trunk".into();
        let mut other = registry.projects[0].clone();
        other.name = "another-project".into();
        other.repo = "another/repository".into();
        registry.projects.push(other);
    }
    for item in items.iter_mut() {
        if item.state == WorkItemState::Running {
            item.project = "another-project".into();
        }
    }
    WorkItemStore {
        version: 1,
        items: items.to_vec(),
    }
    .save(ledger)
    .unwrap();
    registry
}

async fn assert_supersession(proof: &str, source: &str) {
    let dir = foundry_sdk::test_support::MemoryDir::new();
    let git = GitMachine::memory();
    let (checkout, preserved, untouched, before_landing, preserved_hash) =
        supersession_fixture(&git, dir.path(), proof, source);
    let ledger = dir.path().join("work-items.json");
    let mut items = untouched.clone();
    items.push(preserved.clone());
    let (previous, history_path, history) = prior_history(dir.path(), &preserved);
    let registry = two_repositories(&checkout, &mut items, &ledger);
    let untouched: Vec<WorkItem> =
        items.iter().filter(|item| item.id != preserved.id).cloned().collect();
    let agent = Arc::new(LandingAgent(Mutex::new(0)));
    let engine = continuation_engine(&git, agent.clone(), registry.clone(), &ledger);
    let (mut client, mut events) = resume_service(&git, dir.path(), registry.clone(), engine);
    let watch = client
        .watch(crate::proto::WatchRequest {
            project: preserved.project.clone(),
        })
        .await
        .unwrap()
        .into_inner();
    let trace = mint_trace_id();
    client
        .emit(crate::proto::EmitRequest {
            event_type: "execution_requested".into(),
            project: preserved.project.clone(),
            throttle: 0,
            payload_json: serde_json::json!({"project":"test-project", "workflow":"task", "prompt":"Add fresh deliverable"})
                .to_string(),
            trace_id: trace.clone(),
            span_id: String::new(),
            parent_span_id: String::new(),
            source: None,
        })
        .await
        .unwrap();
    let mut observed = Vec::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .unwrap_or_else(|error| panic!("{error}: observed {observed:#?}"))
            .unwrap();
        let done = event.event_type == EventType::WorkItemSettled
            && event.payload["item_id"] == preserved.id;
        observed.push(event);
        if done {
            break;
        }
    }
    assert_watch_matches(watch, &observed).await;
    let terminal = observed.iter().find(|e| e.event_type == EventType::TaskRunCompleted).unwrap();
    assert_eq!(terminal.payload["landed"], true);
    let commit = git.hash(&checkout, "integration-trunk");
    assert_ne!(commit, before_landing);
    assert_ne!(commit, preserved_hash);
    assert_eq!(terminal.payload["preservation_ref"], commit);
    assert!(!Path::new(terminal.payload["task_worktree"].as_str().unwrap()).present());
    let store = WorkItemStore::load(&ledger).unwrap();
    for original in &untouched {
        assert_eq!(store.find(&original.id), Some(original), "{}", original.id);
    }
    let landed = store.find(&preserved.id).unwrap();
    let mut expected = preserved.clone();
    expected.settle_landed(&format!("superseded by {commit}"), landed.settled_at.unwrap());
    expected.disposition.as_mut().unwrap().landed_commit = Some(commit.clone());
    let cleanup = &landed.disposition.as_ref().unwrap().branch_cleanup;
    assert!(
        cleanup.iter().all(|ref_result| !ref_result.deleted),
        "shared evidence must be retained"
    );
    expected.disposition.as_mut().unwrap().branch_cleanup = cleanup.clone();
    assert_eq!(landed, &expected);
    let task = store.items.iter().find(|item| item.trace_id.as_ref() == Some(&trace)).unwrap();
    assert_eq!(task.state, WorkItemState::Landed);
    assert_eq!(task.disposition.as_ref().unwrap().landed_commit.as_ref(), Some(&commit));
    assert_settled_reads(&mut client, dir.path(), &observed, &previous, landed, task, &commit)
        .await;
    assert!(foundry_sdk::files::read(history_path).unwrap().starts_with(&history));
    let bytes = foundry_sdk::files::read(&ledger).unwrap();
    let repeat = foundry_blocks::blocks::SettleWorkItem::with_registry(ledger.clone(), registry)
        .with_shell(git.shell());
    let unexpected = repeat.execute(terminal).await.unwrap().events;
    assert!(
        unexpected.is_empty(),
        "expected `repeat.execute(terminal).await.unwrap().events` to be empty: {unexpected:?}"
    );
    assert_eq!(foundry_sdk::files::read(&ledger).unwrap(), bytes);
    assert_eq!(*agent.0.lock().unwrap(), 2);
}

async fn assert_settled_reads(
    client: &mut crate::chain_tests::InProcessClient,
    dir: &Path,
    observed: &[Event],
    previous: &Event,
    landed: &WorkItem,
    task: &WorkItem,
    commit: &String,
) {
    let mut history = vec![previous.clone()];
    history.extend_from_slice(observed);
    for item in [landed, task] {
        let event = observed
            .iter()
            .find(|event| {
                event.event_type == EventType::WorkItemSettled
                    && event.payload["item_id"] == item.id
            })
            .unwrap();
        assert_eq!(event.project, item.project);
        assert_eq!(event.trace_id, item.trace_id);
        assert_eq!(
            event.parse_payload::<foundry_sdk::payload::WorkItemEventPayload>().unwrap(),
            foundry_sdk::payload::WorkItemEventPayload::from_item(item)
        );
        assert_lifecycle_log_matches(&dir.join("events"), &item.id, &history);
        let read = client
            .get_work_item(crate::proto::GetWorkItemRequest {
                id: item.id.clone(),
            })
            .await
            .unwrap()
            .into_inner()
            .item
            .unwrap();
        assert_eq!(read.id, item.id);
        assert_eq!(read.reason, item.reason);
        assert_eq!(read.landed_commit.as_ref(), Some(commit));
    }
}

fn terminal(item: &WorkItem, landed: bool, commit: &str) -> Event {
    Event::new(
        EventType::TaskRunCompleted,
        item.project.clone(),
        Throttle::Full,
        serde_json::json!({"project": item.project, "success":true, "landed":landed,
            "summary":"ordinary task result", "preservation_ref":commit, "verdict":"complete"}),
    )
    .with_trace_id(item.trace_id.clone())
}

fn unresolved_evidence(
    git: &GitMachine,
    checkout: &Path,
    dir: &Path,
    fault: &str,
    preserved: &mut WorkItem,
) {
    if fault == "ambiguous-bundle" {
        let bundle = dir.join("ambiguous.bundle");
        git.git(
            checkout,
            &[
                "bundle",
                "create",
                bundle.to_str().unwrap(),
                "main",
                "foundry-task/preserved-work",
            ],
        );
        preserved.disposition.as_mut().unwrap().preservation_ref =
            Some(format!("bundle:{}", bundle.display()));
    } else if fault == "missing-bundle" {
        preserved.disposition.as_mut().unwrap().preservation_ref =
            Some(format!("bundle:{}", dir.join("missing.bundle").display()));
    } else if fault == "divergent-remote" {
        git.git(checkout, &["checkout", "-b", "remote-diverged"]);
        foundry_sdk::files::write(checkout.join("remote-only.txt"), "not on trunk").unwrap();
        git.git(checkout, &["add", "remote-only.txt"]);
        git.git(checkout, &["commit", "-m", "remote-only preserved work"]);
        git.git(
            checkout,
            &[
                "push",
                "origin",
                "remote-diverged:refs/heads/foundry-task/preserved-work",
            ],
        );
        git.git(checkout, &["checkout", "main"]);
    } else if fault == "checkout-head" {
        preserved.disposition.as_mut().unwrap().preservation_ref = Some("HEAD".into());
    }
}

#[tokio::test(start_paused = true)]
async fn supersession_git_failures_no_landing_and_failed_save_are_not_proof() {
    for fault in [
        "no-landing",
        "not-a-repository",
        "missing-trunk",
        "save-failure",
        "ambiguous-bundle",
        "missing-bundle",
        "checkout-head",
        "divergent-remote",
    ] {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let git = GitMachine::memory();
        let checkout = git.task_project(dir.path());
        let mut preserved = preserved_parent(&git, &checkout);
        git.git(&checkout, &["merge", "--ff-only", "foundry-task/preserved-work"]);
        let commit = git.hash(&checkout, "main");
        unresolved_evidence(&git, &checkout, dir.path(), fault, &mut preserved);
        let mut running = preserved.clone();
        running.id = "wi_actual_task".into();
        running.state = WorkItemState::Running;
        running.trace_id = Some(mint_trace_id());
        running.disposition = None;
        let ledger = dir.path().join("work-items.json");
        WorkItemStore {
            version: 1,
            items: vec![preserved.clone(), running.clone()],
        }
        .save(&ledger)
        .unwrap();
        let bytes = foundry_sdk::files::read(&ledger).unwrap();
        let registry =
            test_helpers::registry_with_project("test-project", checkout.to_str().unwrap());
        if fault == "not-a-repository" {
            registry.write().unwrap().projects[0].path = dir.path().to_str().unwrap().into();
        }
        if fault == "missing-trunk" {
            registry.write().unwrap().projects[0].branch = "absent-trunk".into();
        }
        if fault == "save-failure" {
            foundry_sdk::files::create_dir(ledger.with_extension("json.tmp")).unwrap();
        }
        let events_dir = dir.path().join("events");
        let (tx, mut watch) = tokio::sync::broadcast::channel(64);
        let mut engine = Engine::new().with_event_broadcaster(tx).with_event_writer(Arc::new(
            foundry_engine::event_writer::EventWriter::new(events_dir.clone()),
        ));
        engine.register(Box::new(
            foundry_blocks::blocks::SettleWorkItem::with_registry(ledger.clone(), registry)
                .with_shell(git.shell()),
        ));
        let outcome = engine.process(terminal(&running, fault != "no-landing", &commit)).await;
        let after = WorkItemStore::load(&ledger).unwrap();
        assert_eq!(after.find(&preserved.id), Some(&preserved), "{fault}");
        let settlements: Vec<_> = outcome
            .events
            .iter()
            .filter(|event| event.event_type == EventType::WorkItemSettled)
            .collect();
        if fault == "save-failure" {
            assert_eq!(foundry_sdk::files::read(&ledger).unwrap(), bytes);
            assert!(settlements.is_empty(), "expected `settlements` to be empty: {settlements:?}");
        } else {
            assert_eq!(settlements.len(), 1);
            assert_eq!(settlements[0].payload["item_id"], running.id);
        }
        if matches!(fault, "not-a-repository" | "missing-trunk") {
            assert!(
                outcome
                    .block_executions
                    .iter()
                    .any(|execution| execution.summary.contains("supersession unresolved"))
            );
        }
        assert!(
            foundry_sdk::work_item_events::read_work_item_events(&events_dir, &preserved.id)
                .unwrap()
                .is_empty(),
            "the preserved item records no lifecycle events"
        );
        while let Ok(event) = watch.try_recv() {
            if event.event_type == EventType::WorkItemSettled {
                assert_eq!(event.payload["item_id"], running.id);
            }
        }
    }
}

/// Commit `files` on the current branch of `checkout`.
fn commit_files(git: &GitMachine, checkout: &Path, files: &[(&str, &str)], message: &str) {
    for (name, content) in files {
        foundry_sdk::files::write(checkout.join(name), content).unwrap();
    }
    git.git(checkout, &["add", "--all"]);
    git.git(checkout, &["commit", "-m", message]);
}

/// A landing settles every open item whose preserved work trunk already
/// holds, whatever the item's open state, by ancestry or, for a squashed
/// continuation, by content containment. Owner-cancelled items and runs that
/// stopped before committing keep their state.
#[tokio::test(start_paused = true)]
async fn landing_settles_needs_decision_and_failed_items_whose_work_reached_trunk() {
    for shape in ["ancestry", "squash"] {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let git = GitMachine::memory();
        let checkout = git.task_project(dir.path());
        // A run that blocked before committing preserves its base unchanged.
        git.git(&checkout, &["branch", "no-commits", "main"]);
        let parent = preserved_parent(&git, &checkout);
        git.git(&checkout, &["checkout", "foundry-task/preserved-work"]);
        commit_files(&git, &checkout, &[("extra.txt", "second half")], "second preserved commit");
        git.git(&checkout, &["checkout", "main"]);
        if shape == "ancestry" {
            git.git(&checkout, &["merge", "--ff-only", "foundry-task/preserved-work"]);
        } else {
            commit_files(
                &git,
                &checkout,
                &[
                    ("preserved.txt", "preserved change"),
                    ("extra.txt", "second half"),
                ],
                "squashed continuation",
            );
        }
        commit_files(&git, &checkout, &[("later.txt", "unrelated")], "later cycle");
        let commit = git.hash(&checkout, "main");
        let earlier = foundry_sdk::time::UtcDateTime::now()
            - foundry_sdk::time::SignedDuration::from_hours(1);
        let open = |id: &str, state: WorkItemState| {
            let mut item = parent.clone();
            item.id = id.into();
            item.state = state;
            item.started_at = Some(earlier);
            item
        };
        let settling = [
            open("wi_preserved", WorkItemState::Preserved),
            open("wi_needs_decision", WorkItemState::NeedsDecision),
            open("wi_failed", WorkItemState::Failed),
        ];
        let mut cancelled = open("wi_owner_cancelled", WorkItemState::NeedsDecision);
        cancelled.settle_cancelled("owner stopped", cancelled.disposition.clone(), earlier);
        let mut blocked = parent.clone();
        blocked.id = "wi_blocked_without_commits".into();
        blocked.state = WorkItemState::NeedsDecision;
        blocked.disposition.as_mut().unwrap().preservation_ref = Some("no-commits".into());
        let mut running = parent.clone();
        running.id = "wi_actual_task".into();
        running.state = WorkItemState::Running;
        running.trace_id = Some(mint_trace_id());
        running.disposition = None;
        let ledger = dir.path().join("work-items.json");
        let mut items = settling.to_vec();
        items.extend([cancelled.clone(), blocked.clone(), running.clone()]);
        WorkItemStore { version: 1, items }.save(&ledger).unwrap();
        let registry =
            test_helpers::registry_with_project("test-project", checkout.to_str().unwrap());
        let mut engine = Engine::new();
        engine.register(Box::new(
            foundry_blocks::blocks::SettleWorkItem::with_registry(ledger.clone(), registry)
                .with_shell(git.shell()),
        ));

        let outcome = engine.process(terminal(&running, true, &commit)).await;

        let store = WorkItemStore::load(&ledger).unwrap();
        let mut announced: Vec<_> = outcome
            .events
            .iter()
            .filter(|event| event.event_type == EventType::WorkItemSettled)
            .map(|event| event.payload["item_id"].as_str().unwrap().to_string())
            .collect();
        announced.sort();
        assert_eq!(
            announced,
            vec![
                "wi_actual_task",
                "wi_failed",
                "wi_needs_decision",
                "wi_preserved"
            ],
            "{shape}"
        );
        for item in &settling {
            let landed = store.find(&item.id).unwrap();
            assert_eq!(landed.state, WorkItemState::Landed, "{shape} {}", item.id);
            assert_eq!(landed.reason, format!("superseded by {commit}"));
            assert_eq!(landed.disposition.as_ref().unwrap().landed_commit.as_ref(), Some(&commit));
        }
        assert_eq!(store.find(&cancelled.id), Some(&cancelled), "{shape}");
        assert_eq!(store.find(&blocked.id), Some(&blocked), "{shape}");
        assert!(
            outcome.block_executions.iter().any(|execution| execution
                .summary
                .contains("no commit made after the item started")),
            "{shape}"
        );
    }
}

struct HeldLandingAgent {
    started: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl AgentGateway for HeldLandingAgent {
    fn invoke<'a>(
        &'a self,
        request: &'a AgentRequest,
    ) -> Pin<Box<dyn std::future::Future<Output = anyhow::Result<AgentResponse>> + Send + 'a>> {
        Box::pin(async move {
            if request.access == foundry_sdk::gateway::AgentAccess::Full {
                self.started.notify_one();
                self.release.notified().await;
                foundry_sdk::files::write(
                    request.working_dir.join("new-task.txt"),
                    "fresh deliverable",
                )?;
                Ok(AgentResponse::success("Implemented"))
            } else {
                Ok(AgentResponse::success("```json\n{\"verdict\":\"complete\"}\n```"))
            }
        })
    }
}

#[tokio::test(start_paused = true)]
async fn automatic_supersession_respects_concurrent_owner_cancellation_and_unrelated_close() {
    let dir = foundry_sdk::test_support::MemoryDir::new();
    let git = GitMachine::memory();
    let (checkout, preserved, untouched, _, _) =
        supersession_fixture(&git, dir.path(), "ancestry", "local");
    let unrelated = untouched
        .iter()
        .find(|item| item.state == WorkItemState::Failed)
        .unwrap()
        .clone();
    let ledger = dir.path().join("work-items.json");
    WorkItemStore {
        version: 1,
        items: vec![preserved.clone(), unrelated.clone()],
    }
    .save(&ledger)
    .unwrap();
    let (previous, log_path, history) = prior_history(dir.path(), &preserved);
    let registry = test_helpers::registry_with_project("test-project", checkout.to_str().unwrap());
    registry.write().unwrap().projects[0].branch = "integration-trunk".into();
    let agent = Arc::new(HeldLandingAgent {
        started: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let engine = continuation_engine(&git, agent.clone(), registry.clone(), &ledger);
    let (mut client, mut events) = resume_service(&git, dir.path(), registry.clone(), engine);
    let watch = client
        .watch(crate::proto::WatchRequest {
            project: preserved.project.clone(),
        })
        .await
        .unwrap()
        .into_inner();
    let trace = mint_trace_id();
    client.emit(crate::proto::EmitRequest {
        event_type: "execution_requested".into(), project: preserved.project.clone(), throttle: 0,
        payload_json: serde_json::json!({"project":preserved.project, "workflow":"task", "prompt":"fresh task"}).to_string(),
        trace_id: trace.clone(), span_id: String::new(), parent_span_id: String::new(), source: None,
    }).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(30), agent.started.notified())
        .await
        .unwrap();
    for item in [&preserved, &unrelated] {
        client
            .close_work_item(crate::proto::CloseWorkItemRequest {
                id: item.id.clone(),
                reason: "owner stopped".into(),
                operator_origin: "owner host".into(),
            })
            .await
            .unwrap();
    }
    let owner_state = WorkItemStore::load(&ledger).unwrap();
    let task = owner_state
        .items
        .iter()
        .find(|item| item.trace_id.as_ref() == Some(&trace))
        .unwrap();
    agent.release.notify_one();
    let mut observed = Vec::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let event = tokio::time::timeout_at(deadline, events.recv()).await.unwrap().unwrap();
        let done =
            event.event_type == EventType::WorkItemSettled && event.payload["item_id"] == task.id;
        observed.push(event);
        if done {
            break;
        }
    }
    assert_watch_matches(watch, &observed).await;
    let after = WorkItemStore::load(&ledger).unwrap();
    for item in [&preserved, &unrelated] {
        assert_eq!(after.find(&item.id), owner_state.find(&item.id));
        assert_eq!(after.find(&item.id).unwrap().state, WorkItemState::Cancelled);
    }
    assert_eq!(after.find(&task.id).unwrap().state, WorkItemState::Landed);
    let terminal = observed
        .iter()
        .find(|event| event.event_type == EventType::TaskRunCompleted)
        .unwrap();
    assert_eq!(terminal.payload["landed"], true);
    let recorded = foundry_sdk::work_item_events::read_work_item_events(
        &dir.path().join("events"),
        &preserved.id,
    )
    .unwrap();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].event_id, previous.id);
    assert_eq!(recorded[1].payload.state, WorkItemState::Cancelled);
    assert_eq!(recorded[1].trace_id, preserved.trace_id);
    assert!(foundry_sdk::files::read(log_path).unwrap().starts_with(&history));
    let repeat = foundry_blocks::blocks::SettleWorkItem::with_registry(ledger, registry)
        .with_shell(git.shell());
    let unexpected = repeat.execute(terminal).await.unwrap().events;
    assert!(
        unexpected.is_empty(),
        "expected `repeat.execute(terminal).await.unwrap().events` to be empty: {unexpected:?}"
    );
}

#[tokio::test(start_paused = true)]
#[allow(
    clippy::too_many_lines,
    reason = "One ordered integration scenario keeps preservation snapshots and exact boundary assertions together"
)]
async fn scheduled_reconciliation_proves_registered_trunk_and_preserves_history() {
    use foundry_blocks::blocks::{ObserveEvents, ReconcileWork};
    use foundry_sdk::payload::WorkReconcileCompletedPayload;
    for proof in ["ancestry", "cherry"] {
        for source in ["local", "remote", "bundle"] {
            let dir = foundry_sdk::test_support::MemoryDir::new();
            let git = GitMachine::memory();
            let (checkout, preserved, mut untouched, trunk, _) =
                supersession_fixture(&git, dir.path(), proof, source);
            // A running item's identity is obtained from durable trace evidence, not its name.
            let active_root = dir.path().join("worktrees/test-project/active-work");
            foundry_sdk::files::create_dir_all(active_root.parent().unwrap()).unwrap();
            git.git(
                &checkout,
                &[
                    "worktree",
                    "add",
                    "-b",
                    "foundry-task/active",
                    active_root.to_str().unwrap(),
                    "integration-trunk",
                ],
            );
            let running = untouched.iter_mut().find(|i| i.state == WorkItemState::Running).unwrap();
            running.disposition = None;
            let active_event = Event::new(EventType::ExecutionRequested, "test-project".into(), Throttle::Full,
                serde_json::json!({"task_worktree": active_root, "task_branch": "foundry-task/active"}))
                .with_trace_id(running.trace_id.clone());
            let active_id = running.id.clone();
            let orphan = dir.path().join("worktrees/test-project/orphan-directory");
            foundry_sdk::files::create_dir_all(&orphan).unwrap();
            foundry_sdk::files::write(orphan.join("keep.txt"), "valuable orphan content").unwrap();
            // Written today, so too young for the orphan sweep.
            foundry_sdk::test_support::set_modified(
                &orphan.join("keep.txt"),
                std::time::SystemTime::now(),
            )
            .unwrap();
            let informational = dir.path().join("personal worktree");
            git.git(
                &checkout,
                &[
                    "worktree",
                    "add",
                    "--detach",
                    informational.to_str().unwrap(),
                    "integration-trunk",
                ],
            );
            git.git(&checkout, &["branch", "foundry-task/local-only", "integration-trunk"]);
            git.git(
                &checkout,
                &[
                    "push",
                    "origin",
                    "integration-trunk:refs/heads/foundry-task/remote-only",
                ],
            );
            git.git(
                &checkout,
                &[
                    "update-ref",
                    "refs/remotes/origin/foundry-task/stale",
                    &trunk,
                ],
            );
            foundry_sdk::files::write(checkout.join("dirty.txt"), "keep dirty checkout").unwrap();
            git.git(&checkout, &["branch", "foundry-task/unlanded", "unmatched"]);
            git.git(
                &checkout,
                &[
                    "push",
                    "origin",
                    "integration-trunk:refs/heads/ambiguous-head",
                ],
            );
            git.git(&checkout, &["branch", "ambiguous-head", "unmatched"]);
            let mut ambiguous = preserved.clone();
            ambiguous.id = "wi_ambiguous_exact".into();
            ambiguous.disposition.as_mut().unwrap().preservation_ref =
                Some("ambiguous-head".into());
            untouched.push(ambiguous);
            let bundle_snapshot = preserved
                .disposition
                .as_ref()
                .unwrap()
                .preservation_ref
                .as_ref()
                .and_then(|reference| reference.strip_prefix("bundle:"))
                .map(|path| (PathBuf::from(path), foundry_sdk::files::read(path).unwrap()));
            let ledger = dir.path().join("work-items.json");
            let mut items = untouched.clone();
            items.push(preserved.clone());
            WorkItemStore { version: 1, items }.save(&ledger).unwrap();
            let (previous, history_path, history) = prior_history(dir.path(), &preserved);
            foundry_engine::event_writer::EventWriter::new(dir.path().join("events"))
                .write(&active_event)
                .unwrap();
            let registry =
                test_helpers::registry_with_project("test-project", checkout.to_str().unwrap());
            registry.write().unwrap().projects[0].branch = "integration-trunk".into();
            let mut engine = Engine::new();
            engine.register(Box::new(
                ReconcileWork::new(
                    registry.clone(),
                    ledger.clone(),
                    dir.path().join("worktrees"),
                    dir.path().join("events"),
                    dir.path().join("reconcile"),
                )
                .with_shell(git.shell()),
            ));
            engine.register(Box::new(
                ObserveEvents::new(dir.path().join("intake"), dir.path().join("watermark"))
                    .with_disk(
                        Vec::new(),
                        foundry_sdk::disk::DiskThreshold {
                            min_free_bytes: 0,
                            min_free_percent: 0,
                        },
                    ),
            ));
            let content_snapshots = [&checkout, &active_root, &informational, &orphan]
                .map(|path| (path.clone(), content_snapshot(path)));
            let status_before = git.git(&checkout, &["status", "--porcelain"]);
            let local_before = git.git(&checkout, &["for-each-ref", "refs/heads"]);
            let remote_before = git.git(&checkout, &["ls-remote", "--heads", "origin"]);
            let (mut client, mut events) = resume_service(&git, dir.path(), registry, engine);
            let watch = client
                .watch(crate::proto::WatchRequest {
                    project: String::new(),
                })
                .await
                .unwrap()
                .into_inner();
            let seed = foundry_sdk::sentinel::SentinelStore::default_seed();
            let scheduled = seed.find_sentinel("work-reconciler").unwrap();
            assert_eq!(
                scheduled.schedule,
                foundry_sdk::sentinel::Schedule::Cron("30 */3 * * *".into())
            );
            let trace = mint_trace_id();
            client
                .emit(crate::proto::EmitRequest {
                    event_type: scheduled.emit.event_type.to_string(),
                    project: scheduled.emit.project.clone(),
                    throttle: 0,
                    payload_json: scheduled.emit.payload.to_string(),
                    trace_id: trace.clone(),
                    span_id: String::new(),
                    parent_span_id: String::new(),
                    source: None,
                })
                .await
                .unwrap();
            let mut observed = Vec::new();
            loop {
                let event = tokio::time::timeout(std::time::Duration::from_secs(20), events.recv())
                    .await
                    .unwrap()
                    .unwrap();
                let done = event.event_type == EventType::OpsObserved;
                observed.push(event);
                if done {
                    break;
                }
            }
            assert_watch_matches(watch, &observed).await;
            let completion = observed
                .iter()
                .find(|e| e.event_type == EventType::WorkReconcileCompleted)
                .unwrap();
            assert_eq!(completion.trace_id.as_ref(), Some(&trace));
            let report: WorkReconcileCompletedPayload = completion.parse_payload().unwrap();
            assert!(report.success, "{:?}", report.errors);
            assert_eq!(report.settled_ids, vec![preserved.id.clone()]);
            let has = |category: &str, identity: &str| {
                report.findings.iter().any(|f| f.category == category && f.identity == identity)
            };
            assert!(has("orphan_worktree", orphan.to_str().unwrap()));
            assert!(has("orphan_branch", "refs/heads/foundry-task/local-only"));
            assert!(has("orphan_branch", "refs/remotes/origin/foundry-task/remote-only"));
            assert!(has("informational", informational.to_str().unwrap()));
            assert!(has("dirty_checkout", checkout.to_str().unwrap()));
            assert!(has("unresolved", "wi_missing"));
            assert!(has("broken_item", "wi_no_evidence"));
            assert!(has("broken_item", "wi_other_project"));
            assert_eq!(report.broken_items, 2);
            assert!(has("unresolved", "wi_edited_squash"));
            assert!(has("unresolved", "wi_ambiguous_exact"));
            assert!(
                report
                    .findings
                    .iter()
                    .any(|f| f.identity == "wi_ambiguous_exact"
                        && f.detail.contains("heads disagree"))
            );
            assert!(
                report.findings.iter().any(|f| f.identity == "refs/heads/foundry-task/unlanded"
                    && f.detail.contains("unmatched patches"))
            );
            assert!(has("orphan_branch", "refs/remotes/origin/foundry-task/stale"));
            assert_eq!(git.hash(&checkout, "refs/remotes/origin/foundry-task/stale"), trunk);
            assert!(!report.findings.iter().any(|f| f.identity == active_root.to_str().unwrap()
                || f.identity == active_id));
            assert!(
                report
                    .findings
                    .iter()
                    .filter(|f| f.category == "orphan_branch"
                        && f.identity != "refs/heads/foundry-task/unlanded"
                        && f.identity != "refs/heads/foundry-task/preserved-work")
                    .all(|f| {
                        f.detail.contains("trunk=integration-trunk; ancestor of registered trunk")
                    })
            );
            assert_eq!(report.orphan_worktrees, 1);
            // A bundle preserves the work outside the branch, so no open item
            // owns the fixture's local preserved branch.
            let bundled = source == "bundle";
            assert_eq!(has("orphan_branch", "refs/heads/foundry-task/preserved-work"), bundled);
            assert_eq!(report.orphan_branches, 4 + usize::from(bundled));
            let digest =
                foundry_sdk::files::read_to_string(report.digest_path.as_ref().unwrap()).unwrap();
            assert_eq!(digest, report.markdown);
            assert!(digest.contains(&preserved.id));
            assert!(digest.contains("foundry-task/remote-only"));
            let ops = observed.last().unwrap();
            assert_eq!(ops.payload["anomaly_present"], true);
            assert_eq!(ops.payload["new_event_count"], 1);
            assert_eq!(ops.payload["events"][0]["summary"], digest);
            let store = WorkItemStore::load(&ledger).unwrap();
            for item in &untouched {
                assert_eq!(store.find(&item.id), Some(item));
            }
            let landed = store.find(&preserved.id).unwrap();
            let mut expected = preserved.clone();
            expected.settle_landed(&format!("superseded by {trunk}"), landed.settled_at.unwrap());
            expected.disposition.as_mut().unwrap().landed_commit = Some(trunk.clone());
            let cleanup = &landed.disposition.as_ref().unwrap().branch_cleanup;
            assert!(
                cleanup.iter().all(|ref_result| !ref_result.deleted),
                "shared evidence must be retained"
            );
            expected.disposition.as_mut().unwrap().branch_cleanup = cleanup.clone();
            assert_eq!(landed, &expected);
            let evidence = foundry_sdk::work_item_events::read_work_item_events(
                &dir.path().join("events"),
                &preserved.id,
            )
            .unwrap();
            assert_eq!(evidence.len(), 2);
            assert_eq!(evidence[0].event_id, previous.id);
            assert_eq!(evidence[1].trace_id, preserved.trace_id);
            assert_eq!(evidence[1].payload.reason, format!("superseded by {trunk}"));
            assert!(foundry_sdk::files::read(&history_path).unwrap().starts_with(&history));
            let fetched = client
                .get_work_item(crate::proto::GetWorkItemRequest {
                    id: preserved.id.clone(),
                })
                .await
                .unwrap()
                .into_inner()
                .item
                .unwrap();
            assert_eq!(fetched.state, "landed");
            assert_eq!(fetched.reason, format!("superseded by {trunk}"));
            let repeat = client
                .reconcile_work(crate::proto::ReconcileWorkRequest::default())
                .await
                .unwrap()
                .into_inner();
            let repeat: WorkReconcileCompletedPayload =
                serde_json::from_str(&repeat.completion_json).unwrap();
            assert!(
                repeat.settled_ids.is_empty(),
                "expected `repeat.settled_ids` to be empty: {:?}",
                repeat.settled_ids
            );
            assert_eq!(
                foundry_sdk::work_item_events::read_work_item_events(
                    &dir.path().join("events"),
                    &preserved.id
                )
                .unwrap()
                .len(),
                2
            );
            assert_eq!(git.git(&checkout, &["for-each-ref", "refs/heads"]), local_before);
            assert_eq!(git.git(&checkout, &["ls-remote", "--heads", "origin"]), remote_before);
            assert_eq!(
                foundry_sdk::files::read_to_string(orphan.join("keep.txt")).unwrap(),
                "valuable orphan content"
            );
            assert_eq!(
                foundry_sdk::files::read_to_string(checkout.join("dirty.txt")).unwrap(),
                "keep dirty checkout"
            );
            for (path, snapshot) in content_snapshots {
                assert_eq!(content_snapshot(&path), snapshot, "{}", path.display());
            }
            assert_eq!(git.git(&checkout, &["status", "--porcelain"]), status_before);
            if let Some((path, bytes)) = bundle_snapshot {
                assert_eq!(foundry_sdk::files::read(path).unwrap(), bytes);
            }
            assert!(active_root.present());
            assert!(informational.present());
        }
    }
}

fn reconciliation_engine(
    shell: Arc<dyn foundry_sdk::gateway::ShellGateway>,
    dir: &Path,
    registry: Arc<RwLock<Registry>>,
    output: PathBuf,
) -> Engine {
    let mut engine = Engine::new();
    engine.register(Box::new(
        foundry_blocks::blocks::ReconcileWork::new(
            registry,
            dir.join("work-items.json"),
            dir.join("worktrees"),
            dir.join("events"),
            output,
        )
        .with_shell(shell),
    ));
    engine.register(Box::new(
        foundry_blocks::blocks::ObserveEvents::new(dir.join("intake"), dir.join("watermark"))
            .with_disk(
                Vec::new(),
                foundry_sdk::disk::DiskThreshold {
                    min_free_bytes: 0,
                    min_free_percent: 0,
                },
            ),
    ));
    engine
}

#[tokio::test(start_paused = true)]
async fn reconcile_service_surfaces_fetch_git_ledger_and_digest_failures() {
    use foundry_sdk::payload::WorkReconcileCompletedPayload;
    for failure in ["fetch", "git", "ledger", "digest"] {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let git = GitMachine::memory();
        let (checkout, preserved, _, _, _) =
            supersession_fixture(&git, dir.path(), "ancestry", "local");
        let ledger = dir.path().join("work-items.json");
        WorkItemStore {
            version: 1,
            items: vec![preserved.clone()],
        }
        .save(&ledger)
        .unwrap();
        let bytes = foundry_sdk::files::read(&ledger).unwrap();
        let registry =
            test_helpers::registry_with_project("test-project", checkout.to_str().unwrap());
        registry.write().unwrap().projects[0].branch = "integration-trunk".into();
        let output = dir.path().join("reconcile");
        match failure {
            "fetch" => assert!(git.succeeds(
                &checkout,
                &[
                    "remote",
                    "set-url",
                    "origin",
                    dir.path().join("absent.git").to_str().unwrap()
                ]
            )),
            "git" => {
                registry.write().unwrap().projects[0].path =
                    dir.path().join("missing checkout").display().to_string();
            }
            "ledger" => foundry_sdk::files::create_dir(ledger.with_extension("json.tmp")).unwrap(),
            "digest" => foundry_sdk::files::write(&output, "block directory creation").unwrap(),
            _ => unreachable!(),
        }
        let engine = reconciliation_engine(git.shell(), dir.path(), registry.clone(), output);
        let (mut client, mut events) = resume_service(&git, dir.path(), registry, engine);
        let error = client
            .reconcile_work(crate::proto::ReconcileWorkRequest::default())
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::Internal);
        let mut observed = Vec::new();
        while let Ok(event) = events.try_recv() {
            observed.push(event);
        }
        let report: WorkReconcileCompletedPayload = observed
            .iter()
            .find(|e| e.event_type == EventType::WorkReconcileCompleted)
            .unwrap()
            .parse_payload()
            .unwrap();
        assert!(!report.success);
        assert!(!report.errors.is_empty(), "expected `report.errors` to be non-empty");
        assert!(observed.iter().any(
            |e| e.event_type == EventType::OpsObserved && e.payload["anomaly_present"] == true
        ));
        if failure == "digest" {
            assert_eq!(report.settled_ids, vec![preserved.id.clone()]);
            assert_eq!(
                WorkItemStore::load(&ledger).unwrap().find(&preserved.id).unwrap().state,
                WorkItemState::Landed
            );
            assert!(report.digest_path.is_none());
            assert!(report.markdown.contains("digest write"));
        } else {
            assert!(
                report.settled_ids.is_empty(),
                "expected `report.settled_ids` to be empty: {:?}",
                report.settled_ids
            );
            assert_eq!(foundry_sdk::files::read(&ledger).unwrap(), bytes);
            assert!(!observed.iter().any(|e| e.event_type == EventType::WorkItemSettled));
            assert!(report.digest_path.is_some());
        }
    }
}

/// `git`, with the first `fetch` held until the test releases it.
struct HeldFetch {
    git: Arc<dyn foundry_sdk::gateway::ShellGateway>,
    held: std::sync::atomic::AtomicBool,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl foundry_sdk::gateway::ShellGateway for HeldFetch {
    fn run<'a>(
        &'a self,
        working_dir: &'a Path,
        command: &'a str,
        args: &'a [&'a str],
        env: Option<&'a [(String, String)]>,
        timeout: Option<std::time::Duration>,
    ) -> Pin<
        Box<dyn Future<Output = anyhow::Result<foundry_sdk::gateway::CommandResult>> + Send + 'a>,
    > {
        Box::pin(async move {
            if args.contains(&"fetch") && !self.held.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                self.entered.notify_one();
                self.release.notified().await;
            }
            self.git.run(working_dir, command, args, env, timeout).await
        })
    }
}

#[tokio::test(start_paused = true)]
async fn reconcile_reloads_under_owner_gate_and_keeps_concurrent_cancellation_and_unrelated_writes()
{
    let dir = foundry_sdk::test_support::MemoryDir::new();
    let git = GitMachine::memory();
    let (checkout, preserved, _, _, _) =
        supersession_fixture(&git, dir.path(), "ancestry", "local");
    let ledger = dir.path().join("work-items.json");
    WorkItemStore {
        version: 1,
        items: vec![preserved.clone()],
    }
    .save(&ledger)
    .unwrap();
    let registry = test_helpers::registry_with_project("test-project", checkout.to_str().unwrap());
    registry.write().unwrap().projects[0].branch = "integration-trunk".into();
    let fetch = Arc::new(HeldFetch {
        git: git.shell(),
        held: std::sync::atomic::AtomicBool::new(false),
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let engine = reconciliation_engine(
        fetch.clone(),
        dir.path(),
        registry.clone(),
        dir.path().join("reconcile"),
    );
    let (mut client, mut events) = resume_service(&git, dir.path(), registry, engine);
    let mut runner = client.clone();
    let invocation = tokio::spawn(async move {
        runner.reconcile_work(crate::proto::ReconcileWorkRequest::default()).await
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), fetch.entered.notified())
        .await
        .unwrap();
    let cancelled = client
        .close_work_item(crate::proto::CloseWorkItemRequest {
            id: preserved.id.clone(),
            reason: "owner stopped work".into(),
            operator_origin: "test owner".into(),
        })
        .await
        .unwrap()
        .into_inner()
        .item
        .unwrap();
    assert_eq!(cancelled.state, "cancelled");
    let mut unrelated = preserved.clone();
    unrelated.id = "wi_unrelated_concurrent".into();
    unrelated.project = "other-project".into();
    {
        let _guard = foundry_sdk::work_item::ledger_write_gate().lock().unwrap();
        let mut store = WorkItemStore::load(&ledger).unwrap();
        store.upsert(unrelated.clone());
        store.save(&ledger).unwrap();
    }
    fetch.release.notify_one();
    let response = tokio::time::timeout(std::time::Duration::from_secs(15), invocation)
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_inner();
    let report: foundry_sdk::payload::WorkReconcileCompletedPayload =
        serde_json::from_str(&response.completion_json).unwrap();
    assert!(
        report.settled_ids.is_empty(),
        "expected `report.settled_ids` to be empty: {:?}",
        report.settled_ids
    );
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.identity == preserved.id && f.detail.contains("ledger changed"))
    );
    let store = WorkItemStore::load(&ledger).unwrap();
    assert_eq!(store.find(&preserved.id).unwrap().state, WorkItemState::Cancelled);
    assert_eq!(store.find(&unrelated.id), Some(&unrelated));
    let mut observed = Vec::new();
    while let Ok(event) = events.try_recv() {
        observed.push(event);
    }
    assert!(
        observed.iter().any(|e| e.event_type == EventType::WorkItemCancelled
            && e.payload["item_id"] == preserved.id)
    );
    assert!(!observed.iter().any(|e| e.event_type == EventType::WorkItemSettled));
}

/// File bytes only: repository object and tracking-ref updates are checked separately.
fn content_snapshot(root: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    fn visit(root: &Path, path: &Path, files: &mut std::collections::BTreeMap<PathBuf, Vec<u8>>) {
        for entry in foundry_sdk::files::read_dir(path).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                if entry.file_name() != ".git" {
                    visit(root, &path, files);
                }
            } else {
                files.insert(
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    foundry_sdk::files::read(path).unwrap(),
                );
            }
        }
    }
    let mut files = std::collections::BTreeMap::new();
    visit(root, root, &mut files);
    files
}
