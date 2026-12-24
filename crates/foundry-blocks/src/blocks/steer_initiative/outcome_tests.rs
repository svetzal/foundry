use super::tests::{Fixture, Trunk, ask};
use super::*;
use crate::gateway::CommandResult;
use crate::gateway::fakes::{FakeAgentGateway, FakeShellGateway, exited, printed};
use std::path::Path;
use std::sync::Mutex;

const DONE: &str = r#"{"action":{"decision":"done","reviews":[{"statement":"works","affirmed":true,"evidence":["sample/contract.rs"]}]},"audits":[]}"#;

fn runner_answer(passed: bool, report: &str) -> CommandResult {
    printed(
        serde_json::json!({"passed":passed,"exit_code":i32::from(!passed),"report":report,"artifacts":["sample/contract.rs"]})
            .to_string(),
    )
}

/// The daemon's host during integration: the fixture's checkout behind Git,
/// and an integration runner. `on_sync` and `on_gate` say what the runner does
/// to the trunk and answers when it is asked to update trunks or run a gate.
fn integration_host(
    fixture: &Fixture,
    on_sync: impl Fn(&mut Trunk, &Path) -> CommandResult + Send + Sync + 'static,
    on_gate: impl Fn(&mut Trunk, &Path) -> CommandResult + Send + Sync + 'static,
) -> Arc<FakeShellGateway> {
    let trunk = Arc::clone(&fixture.trunk);
    let checkout = fixture.root.clone();
    FakeShellGateway::answering(move |call| {
        let mut trunk = trunk.lock().unwrap();
        Ok(match call.command.as_str() {
            "hostname" => printed("daemon-host\n"),
            "python3" if call.args[2].contains("\"mode\":\"sync\"") => {
                on_sync(&mut trunk, &checkout)
            }
            "python3" | "ssh" => on_gate(&mut trunk, &checkout),
            "git" => trunk.git(Path::new(&call.working_dir), &call.args()),
            other => panic!("unexpected command {other}"),
        })
    })
}

/// A host whose trunks are current and whose gate gives one answer.
fn gate_host(fixture: &Fixture, passed: bool, report: &'static str) -> Arc<FakeShellGateway> {
    integration_host(
        fixture,
        |_, _| runner_answer(true, "synced"),
        move |_, _| runner_answer(passed, report),
    )
}

fn gate(fixture: &Fixture, host: Option<&str>) {
    let mut store = CampaignStore::load(&fixture.store).unwrap();
    store.find_initiative_mut("shared").unwrap().done_evidence.insert(0, serde_json::from_value(serde_json::json!({"kind":"gate","command":"test -f sample/contract.rs","artifacts":["sample/contract.rs"],"host":host})).unwrap());
    store.save(&fixture.store).unwrap();
}

#[tokio::test]
async fn failed_gate_becomes_a_finding_and_rewrites_premature_done_to_work() {
    let fixture = Fixture::new();
    gate(&fixture, None);
    let agent = FakeAgentGateway::success_with(DONE);
    let result = fixture
        .steer(agent.clone(), gate_host(&fixture, false, "contract mismatch"))
        .execute(&fixture.trigger_holding_trunks())
        .await
        .unwrap();
    assert!(result.success, "{}", result.summary);
    let store = CampaignStore::load(&fixture.store).unwrap();
    let initiative = store.initiative_view("shared").unwrap();
    assert!(initiative.completion_proposal.is_none());
    assert!(matches!(
        initiative.steering_history[0].decision,
        foundry_sdk::initiative::SteeringDecision::Advance { .. }
    ));
    assert!(
        store
            .list_findings("shared")
            .unwrap()
            .iter()
            .any(|finding| finding.text.contains("contract mismatch"))
    );
    assert!(agent.invocations()[0].prompt.contains("contract mismatch"));
    let fact = result
        .events
        .iter()
        .find(|event| event.event_type == EventType::InitiativeSteered)
        .unwrap();
    assert_eq!(fact.payload["rejected_completion"]["decision"]["decision"], "done");
}

#[tokio::test]
async fn current_gates_and_reviews_propose_done_until_owner_confirmation() {
    let fixture = Fixture::new();
    gate(&fixture, None);
    let agent = FakeAgentGateway::success_with(DONE);
    let result = fixture
        .steer(agent, gate_host(&fixture, true, "sh: exit 0; preserved capture logs"))
        .execute(&fixture.trigger_holding_trunks())
        .await
        .unwrap();
    assert!(result.success, "{}", result.summary);
    let action = result
        .events
        .iter()
        .find(|event| event.event_type == EventType::InitiativeActionRequested)
        .unwrap();
    let apply = fixture.apply();
    let applied = apply.execute(action).await.unwrap();
    assert!(applied.success, "{}", applied.summary);
    let store = CampaignStore::load(&fixture.store).unwrap();
    let initiative = store.initiative_view("shared").unwrap();
    assert!(initiative.completion_proposal.is_some());
    assert!(!initiative.status.is_terminal());
    assert!(
        initiative.completion_receipts.is_empty(),
        "expected `initiative.completion_receipts` to be empty: {:?}",
        initiative.completion_receipts
    );
    assert!(
        initiative.pending_actions.is_empty(),
        "expected `initiative.pending_actions` to be empty: {:?}",
        initiative.pending_actions
    );
    assert!(
        applied.events.is_empty(),
        "expected `applied.events` to be empty: {:?}",
        applied.events
    );
}

/// Propose completion of a review-only initiative, move origin's trunk with
/// `publish`, then steer again. The proposal must not survive the move.
async fn reassess_after_origin_moved(
    fixture: &Fixture,
    shell: Arc<dyn ShellGateway>,
    apply: ApplyInitiativeAction,
    publish: impl FnOnce(),
) {
    let result = fixture
        .steer(FakeAgentGateway::success_with(DONE), Arc::clone(&shell))
        .execute(&fixture.trigger_holding_trunks())
        .await
        .unwrap();
    assert!(result.success, "{}", result.summary);
    let action = result
        .events
        .iter()
        .find(|event| event.event_type == EventType::InitiativeActionRequested)
        .unwrap();
    assert!(apply.execute(action).await.unwrap().success);
    let initiative =
        || CampaignStore::load(&fixture.store).unwrap().initiative_view("shared").unwrap();
    assert!(initiative().completion_proposal.is_some());
    publish();
    let contract = || foundry_sdk::files::read_to_string(fixture.root.join("contract.rs")).unwrap();
    assert_eq!(contract(), "evidence");

    let result = fixture
        .steer(FakeAgentGateway::success_with(ask()), shell)
        .execute(&fixture.trigger_holding_trunks())
        .await
        .unwrap();

    assert!(result.success, "{}", result.summary);
    assert!(initiative().completion_proposal.is_none());
    assert_eq!(initiative().integration_results, []);
    assert_eq!(contract(), "current origin contract");
}

#[tokio::test]
async fn a_review_only_pending_proposal_refreshes_trunks_before_reassessment() {
    let fixture = Fixture::new();
    let origin: Arc<Mutex<Option<&str>>> = Arc::default();
    let published = Arc::clone(&origin);
    let shell = integration_host(
        &fixture,
        move |trunk, checkout| {
            if let Some(contract) = *published.lock().unwrap() {
                trunk.advance(checkout, contract);
            }
            runner_answer(true, "synced")
        },
        |_, _| panic!("a review-only initiative has no gate to run"),
    );

    reassess_after_origin_moved(&fixture, shell.clone(), fixture.apply(), || {
        *origin.lock().unwrap() = Some("current origin contract");
    })
    .await;

    // Before the proposal there was nothing to refresh; the pending proposal
    // is what made the second pass update the trunks.
    let specs: Vec<serde_json::Value> = shell
        .invocations()
        .iter()
        .filter(|call| call.command == "python3")
        .map(|call| serde_json::from_str(&call.args[2]).unwrap())
        .collect();
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0]["mode"], "sync");
    assert_eq!(specs[0]["projects"], serde_json::json!(["sample"]));
}

/// The same reassessment with the real runner fast-forwarding a real checkout.
#[tokio::test]
#[ignore = "integration: real git and python3"]
async fn the_real_runner_refreshes_a_trunk_behind_origin() {
    use crate::blocks::test_helpers::git_repo::{CleanProcessShellGateway, commit, git};
    let fixture = Fixture::on_disk();
    let root = fixture.root.as_path();
    let configure = |dir: &Path| {
        git(dir, &["config", "user.name", "Sandbox"]);
        git(dir, &["config", "user.email", "sandbox@example.invalid"]);
    };
    foundry_sdk::files::write(root.join(".gitignore"), "campaigns.*\nledger.*\ninitiatives/\n")
        .unwrap();
    git(root, &["init", "-q", "-b", "main"]);
    configure(root);
    git(root, &["add", "contract.rs", ".gitignore"]);
    git(root, &["commit", "-q", "-m", "Sandbox contract"]);
    let remote = tempfile::tempdir().unwrap();
    git(
        remote.path(),
        &[
            "clone",
            "-q",
            "--bare",
            root.to_str().unwrap(),
            "origin.git",
        ],
    );
    let origin = remote.path().join("origin.git");
    git(root, &["remote", "add", "origin", origin.to_str().unwrap()]);
    let apply = ApplyInitiativeAction::new(
        fixture.registry.clone(),
        fixture.store.clone(),
        fixture.ledger.clone(),
    );

    reassess_after_origin_moved(&fixture, Arc::new(CleanProcessShellGateway), apply, || {
        git(remote.path(), &["clone", "-q", "origin.git", "upstream"]);
        let upstream = remote.path().join("upstream");
        configure(&upstream);
        commit(&upstream, "contract.rs", "current origin contract", "Updated contract");
        git(&upstream, &["push", "-q", "origin", "main"]);
    })
    .await;
}

#[tokio::test]
async fn trunks_that_cannot_be_updated_fail_every_gate_without_running_one() {
    let fixture = Fixture::new();
    gate(&fixture, None);
    let shell = integration_host(
        &fixture,
        |_, _| exited(1, "origin is unreachable"),
        |_, _| panic!("a gate must not run on trunks that may be old"),
    );
    fixture
        .steer(FakeAgentGateway::success_with(ask()), shell)
        .execute(&fixture.trigger_holding_trunks())
        .await
        .unwrap();
    let initiative =
        CampaignStore::load(&fixture.store).unwrap().initiative_view("shared").unwrap();
    assert!(!initiative.integration_results[0].passed);
    assert!(initiative.integration_results[0].report.contains("origin is unreachable"));
}

#[tokio::test]
async fn stage_records_one_campaign_without_starting_or_spending_a_cycle() {
    let fixture = Fixture::new();
    let agent = FakeAgentGateway::success_with(
        r#"{"action":{"decision":"stage","campaign":{"name":"uncovered","project":"sample","mission":"Connect both contracts","done_evidence":[{"kind":"review","statement":"connected"}]}},"audits":[]}"#,
    );
    let result = fixture
        .steer(agent, fixture.git())
        .execute(&Fixture::trigger(None))
        .await
        .unwrap();
    assert!(result.success, "{}", result.summary);
    let store = CampaignStore::load(&fixture.store).unwrap();
    assert_eq!(store.find("uncovered").unwrap().initiative.as_deref(), Some("shared"));
    assert_eq!(store.shared_cycles_used("shared").unwrap(), 0);
    let action = result
        .events
        .iter()
        .find(|event| event.event_type == EventType::InitiativeActionRequested)
        .unwrap();
    let applied = fixture.apply().execute(action).await.unwrap();
    assert!(applied.success, "{}", applied.summary);
    // Staging starts no work. With members still eligible it asks for one
    // follow-up assessment, which is the only event.
    let kinds: Vec<_> = applied.events.iter().map(|event| &event.event_type).collect();
    assert_eq!(kinds, [&EventType::InitiativeAdvanceRequested], "{:?}", applied.events);
    assert_eq!(applied.events[0].payload["follow_up_of"]["step"], "stage");
}

#[tokio::test]
async fn named_host_uses_ssh_with_remote_registry_and_changed_trunks_fail() {
    let fixture = Fixture::new();
    gate(&fixture, Some("integration.example.invalid"));
    let shell = gate_host(&fixture, true, "remote capture proof");
    let result = fixture
        .steer(FakeAgentGateway::success_with(ask()), shell.clone())
        .execute(&fixture.trigger_holding_trunks())
        .await
        .unwrap();
    assert!(result.success, "{}", result.summary);
    let calls = shell.invocations();
    let remote = calls.iter().find(|call| call.command == "ssh").unwrap();
    assert!(remote.args.iter().any(|arg| arg == "BatchMode=yes"));
    assert!(remote.args.iter().any(|arg| arg == "integration.example.invalid"));
    assert!(remote.args.iter().any(|arg| arg.contains("registry") && arg.contains("--json")));
    let fixture = Fixture::new();
    gate(&fixture, None);
    let shell = integration_host(
        &fixture,
        |_, _| runner_answer(true, "synced"),
        |trunk, checkout| {
            trunk.advance(checkout, "changed during gate");
            runner_answer(true, "command succeeded")
        },
    );
    fixture
        .steer(FakeAgentGateway::success_with(ask()), shell)
        .execute(&fixture.trigger_holding_trunks())
        .await
        .unwrap();
    let initiative =
        CampaignStore::load(&fixture.store).unwrap().initiative_view("shared").unwrap();
    assert!(!initiative.integration_results[0].passed);
    assert!(initiative.integration_results[0].report.contains("Stale"));
}

#[tokio::test]
async fn a_steer_started_beside_member_work_skips_integration_and_records_why() {
    use foundry_sdk::work_item::{WorkItem, WorkItemKind, WorkItemSpec, WorkLane};
    let fixture = Fixture::new();
    gate(&fixture, None);
    // Pacing started the steer beside a member cycle, so it holds no trunk.
    let trigger = fixture.trigger_reserving(&[]);
    let mut ledger = WorkItemStore::load(&fixture.ledger).unwrap();
    ledger.upsert(WorkItem::dispatched(
        WorkItemSpec {
            project: "sample".into(),
            objective: "campaign".into(),
            kind: WorkItemKind::CampaignCycle,
            lane: WorkLane::Campaign,
            origin: "test".into(),
            trace_id: None,
        },
        foundry_sdk::time::UtcDateTime::now(),
    ));
    ledger.save(&fixture.ledger).unwrap();
    // A gate that ran would fail and file a regression finding.
    let shell = gate_host(&fixture, false, "contract mismatch");
    let agent = FakeAgentGateway::success_with(ask());
    let result = fixture.steer(agent.clone(), shell.clone()).execute(&trigger).await.unwrap();
    assert!(result.success, "{}", result.summary);

    let calls = shell.invocations();
    assert!(
        !calls
            .iter()
            .any(|call| matches!(call.command.as_str(), "python3" | "ssh" | "hostname")),
        "integration touched the host or a trunk: {calls:?}"
    );
    assert!(!result.events.iter().any(|event| event.event_type == EventType::FindingRecorded));
    let store = CampaignStore::load(&fixture.store).unwrap();
    let findings = store.list_findings("shared").unwrap();
    assert!(findings.is_empty(), "{findings:?}");
    let initiative = store.initiative_view("shared").unwrap();
    assert!(
        initiative.integration_results.is_empty(),
        "{:?}",
        initiative.integration_results
    );
    let reason = "integration skipped: other work holds initiative trunks: sample";
    assert_eq!(initiative.steering_history[0].integration_skipped.as_deref(), Some(reason));
    assert!(agent.invocations()[0].prompt.contains(reason));
}

#[tokio::test]
async fn premature_done_without_eligible_repairs_records_recovery_and_no_owner_question() {
    let fixture = Fixture::new();
    gate(&fixture, None);
    let mut store = CampaignStore::load(&fixture.store).unwrap();
    for campaign in &mut store.campaigns {
        campaign.status = foundry_sdk::campaign::CampaignStatus::Completed;
    }
    store
        .record_initiative_recovery(
            "shared",
            "old-worker-wait",
            foundry_sdk::recovery::RecoveryKind::UnmetPrecondition,
            "member work was in flight",
            foundry_sdk::time::UtcDateTime::now(),
        )
        .unwrap();
    store.save(&fixture.store).unwrap();
    let agent = FakeAgentGateway::success_with(DONE);
    let mut settled_trigger = fixture.trigger_holding_trunks();
    settled_trigger.payload["trigger_id"] = serde_json::json!("worker-settled");
    let result = fixture
        .steer(agent, gate_host(&fixture, false, "contract probe failed"))
        .execute(&settled_trigger)
        .await
        .unwrap();
    assert!(result.success, "{}", result.summary);
    let action = result
        .events
        .iter()
        .find(|event| event.event_type == EventType::InitiativeActionRequested)
        .unwrap();
    let applied = fixture.apply().execute(action).await.unwrap();
    assert!(applied.success, "{}", applied.summary);
    assert!(
        applied
            .events
            .iter()
            .any(|event| event.event_type == EventType::InitiativeRecoveryRecorded)
    );
    assert!(
        !applied
            .events
            .iter()
            .any(|event| event.event_type == EventType::InitiativeAdvanceRequested),
        "recovery must not spin itself"
    );
    let store = CampaignStore::load(&fixture.store).unwrap();
    let initiative = store.initiative_view("shared").unwrap();
    assert_eq!(
        initiative.open_questions,
        [] as [foundry_sdk::initiative::InitiativeQuestion; 0]
    );
    assert_eq!(
        initiative.owner_decisions,
        [] as [foundry_sdk::initiative::InitiativeOwnerDecision; 0]
    );
    let recovery = initiative.recovery.as_ref().unwrap();
    assert_ne!(
        recovery.id, "old-worker-wait",
        "fresh failed evidence must supersede the earlier settled-work wait"
    );
    assert!(recovery.is_pending(), "replacement is still a wait, never readiness");
    assert_eq!(recovery.kind, foundry_sdk::recovery::RecoveryKind::UnmetPrecondition);
    assert!(recovery.detail.contains("gate 0"), "{}", recovery.detail);
    assert!(initiative.completion_proposal.is_none());
}

#[tokio::test]
async fn fresh_done_evidence_rechecks_a_previous_completion_precondition_without_owner_policy() {
    let fixture = Fixture::new();
    gate(&fixture, None);
    let mut store = CampaignStore::load(&fixture.store).unwrap();
    store
        .record_initiative_recovery(
            "shared",
            "old-gate",
            foundry_sdk::recovery::RecoveryKind::UnmetPrecondition,
            "required initiative gate 0 has no current passing evidence",
            foundry_sdk::time::UtcDateTime::now(),
        )
        .unwrap();
    store.save(&fixture.store).unwrap();
    let agent = FakeAgentGateway::success_with(DONE);
    let result = fixture
        .steer(agent, gate_host(&fixture, true, "current gate capture passes"))
        .execute(&fixture.trigger_holding_trunks())
        .await
        .unwrap();
    assert!(result.success, "{}", result.summary);
    let action = result
        .events
        .iter()
        .find(|event| event.event_type == EventType::InitiativeActionRequested)
        .unwrap();
    let applied = fixture.apply().execute(action).await.unwrap();
    assert!(applied.success, "{}", applied.summary);
    assert!(
        applied
            .events
            .iter()
            .any(|event| event.event_type == EventType::InitiativeRecoveryRechecked)
    );
    let initiative =
        CampaignStore::load(&fixture.store).unwrap().initiative_view("shared").unwrap();
    assert!(initiative.completion_proposal.is_some());
    assert!(!initiative.recovery.unwrap().is_pending());
    assert_eq!(
        initiative.owner_decisions,
        [] as [foundry_sdk::initiative::InitiativeOwnerDecision; 0]
    );
    assert_eq!(
        initiative.open_questions,
        [] as [foundry_sdk::initiative::InitiativeQuestion; 0]
    );
    assert!(
        !initiative.status.is_terminal(),
        "owner completion confirmation is still required"
    );
}
