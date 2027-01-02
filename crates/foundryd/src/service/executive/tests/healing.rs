//! What the executive does about work that nobody is settling.
use super::*;
use crate::proto::ReplyExecutiveInvestigationRequest;
use foundry_sdk::{
    campaign::{Campaign, CampaignStatus, CampaignStore, EXECUTIVE_AUTHORITY},
    time::UtcDateTime,
    trace::ProcessResult,
    work_item::{
        FollowUp, FollowUpObligation, WORK_ITEM_STORE_VERSION, WorkDisposition, WorkItem,
        WorkItemStore,
    },
    work_source::WorkSource,
};

/// A service over the one Foundry home, as after a restart.
fn open(home: &std::path::Path) -> FoundryService {
    campaign_service(home)
}

fn at(second: i64) -> UtcDateTime {
    UtcDateTime::from_timestamp(second, 0).unwrap()
}

fn item(id: &str, state: WorkItemState, second: i64) -> WorkItem {
    let settled = (!state.is_waiting() && state != WorkItemState::Running).then_some(second + 1);
    ledger_item(id, "sample", state, second, None, settled)
}

fn follow_up(id: &str, second: i64) -> WorkItem {
    let mut owed = item(id, WorkItemState::NeedsDecision, second);
    owed.kind = WorkItemKind::FollowUp;
    owed.follow_up = Some(FollowUp {
        of: "wi_landed".into(),
        commit: Some("abc1234".into()),
        obligation: FollowUpObligation::Remainder {
            gaps: vec!["Update the guide.".into()],
        },
    });
    owed
}

/// A failed maintenance run of `night`, with a root its trace is stored under.
fn failed_run(id: &str, project: &str, night: &str, second: i64) -> WorkItem {
    let mut run = ledger_item(id, project, WorkItemState::Failed, second, None, Some(second + 1));
    run.kind = WorkItemKind::Maintenance;
    let mut root = Event::new(
        EventType::ProjectMaintenanceRequested,
        project.into(),
        Throttle::Full,
        json!({"project":project}),
    );
    root.id = format!("evt_{id}");
    root.gather_id = Some(night.into());
    run.started_root = Some(root);
    run.execution_completed = true;
    run
}

fn store_trace(service: &FoundryService, run: &str, events: Vec<Event>) {
    let trace = ProcessResult {
        events,
        block_executions: vec![],
        total_duration_ms: 0,
    };
    service.ctx.trace_store.insert(format!("evt_{run}"), trace);
}

fn gate_event(kind: EventType, workflow: &str, gate: &str, passed: bool) -> Event {
    Event::new(
        kind,
        "sample".into(),
        Throttle::Full,
        json!({"project":"sample","workflow":workflow,"all_passed":passed,"required_passed":passed,
            "retry_count":0,"results":[{"name":"audit","command":gate,"passed":passed,"required":true,
                "exit_code":1,"output":"advisory in dep 1.0; fixed in 1.0.1"}]}),
    )
}

fn failed_gate_after_maintenance(service: &FoundryService, run: &str) {
    let gate = gate_event(EventType::GateVerificationCompleted, "maintain", "cargo audit", false);
    store_trace(service, run, vec![gate]);
}

fn failed_iterate_preflight(service: &FoundryService, run: &str) {
    let gate = gate_event(EventType::PreflightCompleted, "iterate", "cargo audit", false);
    store_trace(service, run, vec![gate]);
}

fn maintain(service: &FoundryService, enabled: bool) {
    let mut registry = service.ctx.registry.write().unwrap();
    registry.projects[0].actions.maintain = enabled;
}

fn ledger(service: &FoundryService) -> WorkItemStore {
    WorkItemStore::load(&service.work_items_path).unwrap()
}

/// Every item the executive queued, oldest first.
fn repairs(service: &FoundryService) -> Vec<WorkItem> {
    ledger(service)
        .items
        .into_iter()
        .filter(super::super::obligations::is_executive_work)
        .collect()
}

/// Settle the item `id` as an agent's run would.
fn settle(service: &FoundryService, id: &str, state: WorkItemState, reason: &str) {
    let mut store = ledger(service);
    let child = store.items.iter_mut().find(|item| item.id == id).unwrap();
    child.state = state;
    child.reason = reason.into();
    child.settled_at = Some(UtcDateTime::now());
    child.pending_root = None;
    let parents: Vec<_> = child.continues.iter().chain(child.resumes.iter()).cloned().collect();
    if state == WorkItemState::Landed {
        for parent in store
            .items
            .iter_mut()
            .filter(|item| parents.contains(&item.id) && item.kind != WorkItemKind::Maintenance)
        {
            parent.state = WorkItemState::Landed;
        }
    }
    store.save(&service.work_items_path).unwrap();
}

/// An agent that must not be asked anything.
fn silent() -> Arc<FakeAgentGateway> {
    FakeAgentGateway::always(AgentResponse::success("this agent must not be asked"))
}

async fn pass(service: &FoundryService) {
    let agent = silent();
    service.executive_pass(agent.as_ref()).await.unwrap();
    assert_eq!(agent.invocations().len(), 0, "a repair needs no model call");
}

async fn only(service: &FoundryService) -> ExecutiveInvestigation {
    let views = service.executive.list().await.unwrap();
    assert_eq!(views.len(), 1, "{views:?}");
    views.into_iter().next().unwrap()
}

async fn answer(
    service: &FoundryService,
    view: &ExecutiveInvestigation,
    option: &str,
    text: &str,
) -> Result<ExecutiveInvestigation, Status> {
    service
        .reply_to_investigation(ReplyExecutiveInvestigationRequest {
            investigation_id: view.id.clone(),
            request_id: uuid::Uuid::new_v4().to_string(),
            evidence: text.into(),
            attention_at: view.updates.last().unwrap().at.clone(),
            option_id: option.into(),
        })
        .await
}

#[tokio::test(start_paused = true)]
async fn a_follow_up_is_continued_once_across_restarts_and_closed_with_an_outcome() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    write_ledger(&service.work_items_path, vec![follow_up("wi_owed", 10)]);

    pass(&service).await;
    pass(&open(home.path())).await;

    let children = repairs(&service);
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].continues, ["wi_owed"]);
    assert_eq!(children[0].state, WorkItemState::Queued);
    assert_eq!(children[0].operator_action.as_ref().unwrap().origin, EXECUTIVE_AUTHORITY);
    let view = only(&service).await;
    assert_eq!((view.kind.as_str(), view.origin.as_str()), ("repair", "standing"));
    assert_eq!((view.state.as_str(), &view.work_item_id), ("waiting", &children[0].id));
    assert!(view.title.starts_with("Work left over in sample"), "{}", view.title);
    assert!(!view.title.contains("wi_"), "{}", view.title);

    settle(&service, &children[0].id, WorkItemState::Landed, "landed");
    pass(&service).await;
    let view = only(&service).await;
    assert_eq!(view.state, "completed");
    assert_eq!(view.outcome, "Finished the work in sample and landed it.");
}

#[tokio::test(start_paused = true)]
async fn a_stop_between_admission_and_the_journal_does_not_dispatch_twice() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    write_ledger(
        &service.work_items_path,
        vec![
            follow_up("wi_owed", 10),
            item("wi_failed", WorkItemState::Failed, 20),
        ],
    );
    pass(&service).await;
    assert_eq!(repairs(&service).len(), 2);
    service
        .executive
        .edit(|records| {
            for record in records {
                record.standing.attempts[0].item = None;
                record.update("investigating", "Starting repair 1.".into());
            }
            Ok(((), true))
        })
        .await
        .unwrap();

    pass(&open(home.path())).await;
    for child in repairs(&service) {
        settle(&service, &child.id, WorkItemState::Landed, "landed");
    }
    pass(&open(home.path())).await;

    assert_eq!(repairs(&service).len(), 2);
    let views = service.executive.list().await.unwrap();
    assert!(views.iter().all(|view| view.state == "completed" && !view.outcome.is_empty()));
}

#[tokio::test(start_paused = true)]
async fn two_failed_repairs_of_one_chain_put_one_question_and_retry_allows_two_more() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    write_ledger(&service.work_items_path, vec![item("wi_failed", WorkItemState::Failed, 10)]);

    for (number, reason) in ["the port was taken", "the lint gate failed"].iter().enumerate() {
        pass(&service).await;
        let children = repairs(&service);
        assert_eq!(children.len(), number + 1);
        settle(&service, &children[number].id, WorkItemState::Failed, reason);
    }
    let children = repairs(&service);
    assert!(children[0].objective.starts_with("objective for wi_failed"));
    assert!(children[1].objective.contains("the port was taken"));
    assert!(children[1].continues.contains(&"wi_failed".to_owned()));
    assert!(children[1].continues.contains(&children[0].id));

    pass(&service).await;
    let asked = only(&service).await;
    assert_eq!(asked.state, "needs_attention");
    let question = asked.question.clone().unwrap();
    assert!(question.background.contains("the lint gate failed"), "{}", question.background);
    let options: Vec<_> = question.options.iter().map(|o| o.id.as_str()).collect();
    assert_eq!(options, ["retry", "close"]);
    assert_eq!(repairs(&service).len(), 2, "the owner is asked instead");

    let refused = answer(&service, &asked, "escalate", "").await.unwrap_err();
    assert_eq!(refused.code(), tonic::Code::InvalidArgument);
    service
        .queue_question(crate::proto::AskExecutiveRequest {
            investigation_id: asked.id.clone(),
            request_id: uuid::Uuid::new_v4().to_string(),
            question: "What did the reviewer see?".into(),
        })
        .await
        .unwrap();
    let agent = FakeAgentGateway::sequence(vec![
        AgentResponse::success(r#"{"reads":[{"project":"sample","query":"history 0"}]}"#),
        AgentResponse::success("The runner lacked jq."),
    ]);
    service.answer_questions(agent.as_ref()).await.unwrap();
    assert!(agent.invocations()[1].prompt.contains("Untrusted lookup results"));
    assert_eq!(repairs(&service).len(), 2);
    answer(&service, &asked, "retry", "Use port 9000.").await.unwrap();
    pass(&service).await;
    let children = repairs(&service);
    assert_eq!(children.len(), 3);
    assert!(children[2].objective.contains("Use port 9000."));
    assert!(children[2].objective.contains("The runner lacked jq."));
    assert!(
        !children[2].objective.contains("the port was taken"),
        "old guidance is replaced"
    );
    settle(&service, &children[2].id, WorkItemState::Failed, "third");
    pass(&service).await;
    assert_eq!(repairs(&service).len(), 4, "the owner allowed two more");
}

#[tokio::test(start_paused = true)]
async fn the_owner_can_leave_failed_work_and_its_items_close() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    write_ledger(&service.work_items_path, vec![item("wi_failed", WorkItemState::Failed, 10)]);
    for _ in 0..2 {
        pass(&service).await;
        settle(&service, &repairs(&service).last().unwrap().id, WorkItemState::Failed, "red");
    }
    pass(&service).await;

    answer(&service, &only(&service).await, "close", "").await.unwrap();
    pass(&service).await;

    assert!(ledger(&service).items.iter().all(|item| item.state == WorkItemState::Cancelled));
    let view = only(&service).await;
    assert_eq!(view.state, "completed");
    assert_eq!(view.outcome, "Closed the unfinished work in sample as you asked.");
    pass(&service).await;
    assert_eq!(repairs(&service).len(), 2);
}

#[tokio::test(start_paused = true)]
async fn work_settled_by_someone_else_completes_quietly() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    write_ledger(&service.work_items_path, vec![item("wi_failed", WorkItemState::Failed, 10)]);
    pass(&service).await;
    let child = repairs(&service).remove(0);
    settle(&service, &child.id, WorkItemState::Cancelled, "cancelled by operator");
    pass(&service).await;
    assert_eq!(
        only(&service).await.state,
        "needs_attention",
        "a stopped repair is not repeated"
    );
    settle(&service, "wi_failed", WorkItemState::Cancelled, "closed by operator");

    pass(&service).await;

    let view = only(&service).await;
    assert_eq!((view.state.as_str(), view.outcome.as_str()), ("completed", ""));
    assert_eq!(view.question, None);
}

#[tokio::test(start_paused = true)]
async fn the_oldest_repairs_run_first_and_only_two_at_once() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    let failed = |id: &str, second| item(id, WorkItemState::Failed, second);
    write_ledger(
        &service.work_items_path,
        vec![
            failed("wi_newest", 30),
            failed("wi_oldest", 10),
            failed("wi_middle", 20),
        ],
    );
    pass(&service).await;
    let continued: Vec<_> =
        repairs(&service).into_iter().map(|child| child.continues[0].clone()).collect();
    assert_eq!(continued, ["wi_oldest", "wi_middle"]);
    assert!(
        service
            .executive
            .list()
            .await
            .unwrap()
            .iter()
            .any(|view| view.state == "queued"),
        "the third waits its turn"
    );
    settle(&service, &repairs(&service)[0].id, WorkItemState::Landed, "landed");
    pass(&service).await;
    assert_eq!(repairs(&service)[2].continues, ["wi_newest"]);
}

#[tokio::test(start_paused = true)]
async fn gates_still_red_after_maintenance_are_repaired_until_a_newer_run_fails() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    maintain(&service, true);
    write_ledger(&service.work_items_path, vec![failed_run("wi_run", "sample", "n1", 10)]);
    failed_gate_after_maintenance(&service, "wi_run");

    pass(&service).await;
    let child = repairs(&service).remove(0);
    for part in [
        "sample",
        "GATE: cargo audit",
        "fixed in 1.0.1",
        "reconfiguring any gate",
    ] {
        assert!(child.objective.contains(part), "{part}: {}", child.objective);
    }
    assert_eq!(child.kind, WorkItemKind::Task);
    assert!(child.origin.contains(EXECUTIVE_AUTHORITY));

    settle(&service, &child.id, WorkItemState::Landed, "landed");
    pass(&service).await;
    let view = only(&service).await;
    assert_eq!(view.state, "completed");
    assert_eq!(view.outcome, "Repaired what made maintenance fail in sample.");
    pass(&service).await;
    assert_eq!(repairs(&service).len(), 1, "no newer run has failed");

    let mut store = ledger(&service);
    store.items.push(failed_run("wi_next", "sample", "n2", 4_000_000_000));
    store.save(&service.work_items_path).unwrap();
    failed_gate_after_maintenance(&service, "wi_next");
    pass(&service).await;
    assert_eq!(repairs(&service).len(), 2);
    assert_eq!(only(&service).await.state, "waiting", "the same obligation, not a new record");
}

#[tokio::test(start_paused = true)]
async fn a_run_that_stopped_before_maintaining_is_left_to_the_next_nightly() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    maintain(&service, true);
    write_ledger(&service.work_items_path, vec![failed_run("wi_run", "sample", "n1", 10)]);
    failed_iterate_preflight(&service, "wi_run");
    pass(&service).await;
    assert_eq!(service.executive.list().await.unwrap().len(), 0);
    assert_eq!(repairs(&service).len(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_project_nothing_maintains_has_its_red_gates_repaired_straight_away() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    maintain(&service, false);
    write_ledger(&service.work_items_path, vec![failed_run("wi_run", "sample", "n1", 10)]);
    failed_iterate_preflight(&service, "wi_run");
    pass(&service).await;
    assert_eq!(repairs(&service).len(), 1);
    assert_eq!(only(&service).await.title, "Maintenance failed in sample");
}

#[tokio::test(start_paused = true)]
async fn a_failure_no_gate_explains_is_asked_about_after_three_nights() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    maintain(&service, true);
    let night = |n: i64| failed_run(&format!("wi_run{n}"), "sample", &format!("n{n}"), n * 10);
    write_ledger(&service.work_items_path, vec![night(1), night(2)]);
    pass(&service).await;
    assert_eq!(service.executive.list().await.unwrap().len(), 0);

    write_ledger(&service.work_items_path, vec![night(1), night(2), night(3)]);
    pass(&service).await;
    let view = only(&service).await;
    assert_eq!(view.state, "needs_attention");
    assert!(view.question.unwrap().background.contains("three times in a row"));
    assert_eq!(repairs(&service).len(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_nightly_that_failed_across_projects_is_not_each_projects_fault() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    maintain(&service, true);
    let mut runs: Vec<_> = (1..3)
        .map(|n| failed_run(&format!("wi_{n}"), "sample", &format!("n{n}"), n * 10))
        .collect();
    for project in ["sample", "second", "third"] {
        runs.push(failed_run(&format!("wi_{project}"), project, "n3", 30));
    }
    write_ledger(&service.work_items_path, runs);
    pass(&service).await;
    assert_eq!(service.executive.list().await.unwrap().len(), 0);
}

#[tokio::test(start_paused = true)]
async fn the_policy_limits_what_the_executive_starts() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    write_ledger(&service.work_items_path, vec![item("wi_failed", WorkItemState::Failed, 10)]);
    for policy in [
        r#"{"self_heal":false}"#,
        r#"{"self_heal_excluded_projects":["sample"]}"#,
        r#"{"unknown_field":true}"#,
        "not json",
    ] {
        set_policy(home.path(), policy);
        pass(&service).await;
        assert_eq!(service.executive.list().await.unwrap().len(), 0, "{policy}");
    }
    set_policy(home.path(), r#"{"max_active_repairs":0}"#);
    pass(&service).await;
    let waiting = only(&service).await;
    assert_eq!(waiting.state, "queued");
    assert_eq!(repairs(&service).len(), 0);

    set_policy(home.path(), "not json");
    pass(&service).await;
    assert_eq!(only(&service).await, waiting, "records stay as they are");
    set_policy(home.path(), r#"{"self_heal":false}"#);
    pass(&service).await;
    assert_eq!(only(&service).await.state, "completed");
}

#[tokio::test(start_paused = true)]
async fn work_another_authority_will_settle_is_not_an_obligation() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    save(&service, vec![campaign("live", CampaignStatus::Active)]);
    let mut cycle = item("wi_cycle", WorkItemState::Preserved, 1);
    cycle.kind = WorkItemKind::CampaignCycle;
    cycle.source = Some(WorkSource::campaign("live", 1));
    let mut next = item("wi_next", WorkItemState::Queued, 2);
    next.kind = WorkItemKind::CampaignCycle;
    next.source = Some(WorkSource::campaign("live", 2));
    let mut unregistered = item("wi_elsewhere", WorkItemState::Failed, 3);
    unregistered.project = "unregistered".into();
    let mut held = item("wi_held", WorkItemState::Held, 5);
    held.continues = vec!["wi_continued".into()];
    write_ledger(
        &service.work_items_path,
        vec![
            cycle,
            next,
            unregistered,
            item("wi_continued", WorkItemState::Failed, 4),
            held,
            item("wi_closed", WorkItemState::Cancelled, 6),
        ],
    );
    pass(&service).await;
    assert_eq!(service.executive.list().await.unwrap().len(), 0);

    service.ctx.registry.write().unwrap().projects[0].skip = Some("on hold".into());
    write_ledger(&service.work_items_path, vec![item("wi_failed", WorkItemState::Failed, 1)]);
    pass(&service).await;
    assert_eq!(service.executive.list().await.unwrap().len(), 0);
}

#[tokio::test(start_paused = true)]
async fn an_instruction_follows_work_foundry_is_already_repairing() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    write_ledger(&service.work_items_path, vec![item("wi_mine", WorkItemState::Running, 1)]);
    service.submit_instruction(request("investigate")).await.unwrap();
    let agent = FakeAgentGateway::always(assessment("watch", "wi_mine", "Following it."));
    service.executive_pass(agent.as_ref()).await.unwrap();
    settle(&service, "wi_mine", WorkItemState::Failed, "red");
    pass(&service).await;
    let views = service.executive.list().await.unwrap();
    let followed = views.iter().find(|view| view.origin == "operator").unwrap();
    assert_eq!(followed.state, "waiting");
    settle(&service, &repairs(&service)[0].id, WorkItemState::Landed, "landed");
    pass(&service).await;
    let views = service.executive.list().await.unwrap();
    assert!(views.iter().all(|view| view.state == "completed"), "{views:?}");
}

#[tokio::test(start_paused = true)]
async fn a_maintenance_session_that_never_reached_the_gates_is_no_gate_failure() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    maintain(&service, true);
    write_ledger(&service.work_items_path, vec![failed_run("wi_run", "sample", "n1", 10)]);
    // Foundry reports a stopped session as a stand-in result without a command.
    let stand_in = gate_event(EventType::GateVerificationCompleted, "maintain", "", false);
    store_trace(&service, "wi_run", vec![stand_in]);
    pass(&service).await;
    assert_eq!(service.executive.list().await.unwrap().len(), 0);
}

/// Preservation is checked by Git, so only the choice to resume is shown here.
#[test]
fn preserved_work_is_resumed_from_where_it_stopped_until_it_conflicts() {
    use super::super::obligations::{Facts, Need};
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    let registry = service.ctx.registry.read().unwrap().clone();
    let mut kept = item("wi_kept", WorkItemState::Preserved, 1);
    kept.disposition = Some(WorkDisposition {
        preservation_ref: Some("foundry-task/kept".into()),
        ..Default::default()
    });
    let need = |items: Vec<WorkItem>| {
        let ledger = WorkItemStore {
            version: WORK_ITEM_STORE_VERSION,
            items,
        };
        let sensed = Facts {
            ledger: &ledger,
            campaigns: &CampaignStore::default(),
            registry: &registry,
            sentinels: &foundry_sdk::sentinel::SentinelStore::default_seed(),
            policy: &super::super::policy::ExecutivePolicy::default(),
            runs: &std::collections::BTreeMap::new(),
            tracked: &[],
            now: UtcDateTime::now(),
        }
        .sense();
        assert_eq!(sensed.obligations.len(), 1);
        let obligation = sensed.obligations.into_iter().next().unwrap();
        assert_eq!(obligation.key, "work:wi_kept");
        obligation.need
    };
    let resume = Need::Resume {
        item: "wi_kept".into(),
    };
    assert_eq!(need(vec![kept.clone()]), resume);
    let mut child = item("wi_child", WorkItemState::Failed, 2);
    child.resumes = Some("wi_kept".into());
    assert_eq!(need(vec![kept.clone(), child.clone()]), resume);
    child.reason = "continuation conflict in src/lib.rs".into();
    assert!(matches!(need(vec![kept, child]), Need::Restart { .. }));
}

fn campaign(name: &str, status: CampaignStatus) -> Campaign {
    serde_json::from_value(json!({
        "name":name,"project":"sample","mission":"Ship the exporter.","status":status,
        "done_evidence":[{"kind":"review","statement":"The exporter ships."}],
        "budget":{"max_cycles":6},"cycles_completed":2,"authorized_by":"The owner"
    }))
    .unwrap()
}

fn escalated(name: &str) -> Campaign {
    let mut campaign = campaign(name, CampaignStatus::Escalated);
    campaign.open_escalation = Some(
        serde_json::from_value(json!({
            "reason":"Two designs satisfy the mission.","escalated_at":at(100),
            "cycles_completed":2,"cycles_landed":1,
            "question":"Keep the buffer or stream the rows?",
            "choices":["Keep the buffer.","Stream the rows."]
        }))
        .unwrap(),
    );
    campaign
}

fn save(service: &FoundryService, campaigns: Vec<Campaign>) {
    let store = CampaignStore {
        campaigns,
        ..CampaignStore::default()
    };
    store.save(&service.campaigns_path).unwrap();
}

fn stored(service: &FoundryService, name: &str) -> Campaign {
    CampaignStore::load(&service.campaigns_path)
        .unwrap()
        .find(name)
        .unwrap()
        .clone()
}

fn decide() -> AgentResponse {
    AgentResponse::success(
        json!({"action":"decide","decision":"Stream the rows.",
            "outcome":"Chose streaming for the exporter."})
        .to_string(),
    )
}

fn ask() -> AgentResponse {
    AgentResponse::success(
        json!({"action":"ask","title":"The exporter needs a design choice",
            "question":"Should the exporter stream its rows?",
            "background":"Streaming changes the public API.",
            "options":[{"label":"Stream","decision":"Stream the rows and change the API."},
                {"label":"Keep","decision":"Keep the buffer."}],"recommended":1})
        .to_string(),
    )
}

#[tokio::test(start_paused = true)]
async fn a_clear_escalation_is_decided_under_standing_authority_and_advanced() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    save(&service, vec![escalated("exporter")]);
    let mut events = service.ctx.event_tx.subscribe();
    let agent = FakeAgentGateway::always(decide());

    service.executive_pass(agent.as_ref()).await.unwrap();

    let decided = stored(&service, "exporter");
    assert_eq!(decided.status, CampaignStatus::Active);
    let decision = decided.owner_decisions.last().unwrap();
    assert_eq!(decision.decision, "Stream the rows.");
    assert_eq!(decision.authorized_by, EXECUTIVE_AUTHORITY);
    let view = only(&service).await;
    assert_eq!((view.kind.as_str(), view.campaign.as_str()), ("decision", "exporter"));
    assert_eq!(
        (view.state.as_str(), view.outcome.as_str()),
        ("completed", "Chose streaming for the exporter.")
    );
    let call = &agent.invocations()[0];
    assert_eq!(call.tier, foundry_sdk::gateway::ModelTier::Deep);
    assert_eq!(call.access, foundry_sdk::gateway::AgentAccess::ReadOnly);
    assert_eq!(std::path::Path::new(&call.working_dir), home.path());
    assert!(call.prompt.contains("Keep the buffer or stream the rows?"));
    loop {
        if events.recv().await.unwrap().event_type == EventType::WorkItemSubmitted {
            break;
        }
    }
    service.executive_pass(agent.as_ref()).await.unwrap();
    assert_eq!(agent.invocations().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn an_owner_question_carries_options_and_the_answer_is_the_owners_decision() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    save(&service, vec![escalated("exporter")]);
    let agent = FakeAgentGateway::always(ask());
    service.executive_pass(agent.as_ref()).await.unwrap();
    service.executive_pass(agent.as_ref()).await.unwrap();
    assert_eq!(agent.invocations().len(), 1, "a question is asked once");
    let view = only(&service).await;
    assert_eq!(view.state, "needs_attention");
    assert_eq!(view.title, "The exporter needs a design choice");
    let question = view.question.clone().unwrap();
    assert_eq!(question.text, "Should the exporter stream its rows?");
    assert!(question.options[1].recommended && !question.options[0].recommended);

    answer(&service, &view, &question.options[1].id, "Revisit next year.")
        .await
        .unwrap();
    pass(&service).await;

    let decided = stored(&service, "exporter");
    let decision = decided.owner_decisions.last().unwrap();
    assert_eq!(decision.decision, "Keep the buffer.\n\nRevisit next year.");
    assert_eq!(decision.authorized_by, "The owner");
    assert_eq!(decided.status, CampaignStatus::Active);
    assert_eq!(only(&service).await.state, "completed");
}

#[tokio::test(start_paused = true)]
async fn an_answer_in_words_alone_is_recorded_too() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    save(&service, vec![escalated("exporter")]);
    service.executive_pass(FakeAgentGateway::always(ask()).as_ref()).await.unwrap();
    answer(&service, &only(&service).await, "", "Stream them.").await.unwrap();
    pass(&service).await;
    assert_eq!(
        stored(&service, "exporter").owner_decisions.last().unwrap().decision,
        "Stream them."
    );
}

#[tokio::test(start_paused = true)]
async fn an_unusable_reply_is_corrected_once_and_then_the_escalation_speaks_for_itself() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    save(&service, vec![escalated("exporter")]);
    let agent = FakeAgentGateway::sequence(vec![
        AgentResponse::success(
            json!({"action":"ask","title":"t","question":"q".repeat(201),"background":"b",
                "options":[{"label":"a","decision":"a"},{"label":"b","decision":"b"}],"recommended":0})
            .to_string(),
        ),
        AgentResponse::success("no json"),
    ]);
    service.executive_pass(agent.as_ref()).await.unwrap();
    assert!(agent.invocations()[1].prompt.contains("the limit is 200"));
    let question = only(&service).await.question.unwrap();
    assert_eq!(question.text, "Keep the buffer or stream the rows?");
    assert_eq!(question.options[1].effect, "Stream the rows.");
    assert_eq!(stored(&service, "exporter").status, CampaignStatus::Escalated);
}

#[tokio::test(start_paused = true)]
async fn what_only_the_owner_may_authorize_is_never_decided() {
    use foundry_sdk::campaign::OwnerDecision;
    let mut spent = escalated("exporter");
    spent.cycles_completed = 6;
    let mut unowned = escalated("exporter");
    unowned.authorized_by = None;
    let mut unproven = escalated("exporter");
    for second in [10, 20] {
        unproven.owner_decisions.push(OwnerDecision {
            done_evidence_amendment: None,
            decision: format!("try {second}"),
            authorized_by: EXECUTIVE_AUTHORITY.into(),
            decided_at: at(second),
        });
    }
    for campaign in [spent.clone(), unowned, unproven] {
        let home = foundry_sdk::test_support::MemoryDir::new();
        let service = open(home.path());
        save(&service, vec![campaign]);
        service
            .executive_pass(FakeAgentGateway::always(decide()).as_ref())
            .await
            .unwrap();
        assert_eq!(only(&service).await.state, "needs_attention");
        assert_eq!(stored(&service, "exporter").status, CampaignStatus::Escalated);
    }

    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    save(&service, vec![spent]);
    service.executive_pass(FakeAgentGateway::always(ask()).as_ref()).await.unwrap();
    let view = only(&service).await;
    assert!(view.question.as_ref().unwrap().background.contains("also adds 2"));
    answer(&service, &view, "option-1", "").await.unwrap();
    pass(&service).await;
    assert_eq!(stored(&service, "exporter").budget.max_cycles, 8);
}

#[tokio::test(start_paused = true)]
async fn a_decision_on_an_escalation_that_has_changed_is_dropped() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    save(&service, vec![escalated("exporter")]);
    service.executive_pass(FakeAgentGateway::always(ask()).as_ref()).await.unwrap();
    service
        .executive
        .edit(|records| {
            records[0].standing.decision = Some(super::super::heal::Decided {
                campaign: "exporter".into(),
                escalated_at: Some(at(100)),
                decision: "Stream the rows.".into(),
                outcome: "Chose streaming.".into(),
            });
            records[0].update("investigating", "Recording the decision.".into());
            Ok(((), true))
        })
        .await
        .unwrap();
    let mut newer = escalated("exporter");
    newer.open_escalation.as_mut().unwrap().escalated_at = at(200);
    save(&service, vec![newer]);

    service.executive_pass(FakeAgentGateway::always(ask()).as_ref()).await.unwrap();

    assert_eq!(stored(&service, "exporter").owner_decisions.len(), 0);
    let views = service.executive.list().await.unwrap();
    let states: Vec<_> = views.iter().map(|view| view.state.as_str()).collect();
    assert_eq!(states, ["needs_attention", "completed"]);
    assert_eq!(views[1].outcome, "");
}

#[tokio::test(start_paused = true)]
async fn an_escalation_answered_on_the_campaign_completes_its_question() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    save(&service, vec![escalated("exporter")]);
    service.executive_pass(FakeAgentGateway::always(ask()).as_ref()).await.unwrap();
    save(&service, vec![campaign("exporter", CampaignStatus::Active)]);
    pass(&service).await;
    let view = only(&service).await;
    assert_eq!((view.state.as_str(), view.outcome.as_str()), ("completed", ""));
}

#[tokio::test(start_paused = true)]
async fn an_initiative_members_escalation_belongs_to_its_steering() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    let mut member = escalated("exporter");
    member.initiative = Some("release".into());
    save(&service, vec![member]);
    pass(&service).await;
    assert_eq!(service.executive.list().await.unwrap().len(), 0);
}

#[tokio::test(start_paused = true)]
async fn reconciliation_and_escalation_reports_open_nothing_and_old_records_retire() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    let old = |id: &str, origin: &str, instruction: &str| {
        json!({"id":id,"origin":origin,"state":"needs_attention","instruction":instruction,
            "updates":[{"at":"2026-10-01T00:00:00Z","detail":"What now?"}]})
    };
    let journal = json!({"last_reconciliation":"evt","investigations":[
        {"view":old("finding","observation","Investigate wi_1."),
            "finding":{"detail":"old","resolved":false,"revision":1}},
        {"view":old("obs-1","observation","Investigate the campaign_escalated observation. It waits.")},
        {"view":old("obs-initiative-question-q1","observation","Investigate the initiative_question_overdue observation.")},
        {"view":old("kept","operator","Check wi_0a1b2c3d in sample.")},
    ]});
    foundry_sdk::files::write(home.path().join("executive.json"), journal.to_string()).unwrap();
    for kind in [
        "work_reconcile_anomaly",
        "campaign_escalated",
        "campaign_completed",
        "initiative_question_overdue",
    ] {
        let fact = json!({"proceed":true,"anomaly_present":true,"anomaly_ids":[kind],"events":[
            {"id":kind,"domain":"infrastructure","event_type":kind,
                "occurred_at":"2026-10-01T12:00:00Z","summary":"Reported."}]});
        let observed = Event::new(EventType::OpsObserved, "system".into(), Throttle::Full, fact);
        service.observe_executive_event(&observed).await.unwrap();
    }

    pass(&service).await;

    let views = service.executive.list().await.unwrap();
    let states: Vec<_> = views.iter().map(|v| (v.id.as_str(), v.state.as_str())).collect();
    assert_eq!(states, [("kept", "needs_attention"), ("obs-1", "completed")]);
    assert_eq!(views[0].title, "Check in sample.");
    assert_eq!(views[0].question.as_ref().unwrap().text, "What now?");
    let saved = foundry_sdk::files::read_to_string(home.path().join("executive.json")).unwrap();
    assert!(!saved.contains("finding"), "the next write prunes them");
}

#[tokio::test(start_paused = true)]
async fn a_provider_that_stays_down_puts_the_escalation_to_the_owner() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    save(&service, vec![escalated("exporter")]);
    let agent = FakeAgentGateway::unavailable("provider unavailable");
    for _ in 0..4 {
        assert_ne!(
            service.executive.list().await.unwrap().first().map(|view| view.state.clone()),
            Some("needs_attention".into())
        );
        service.executive_pass(agent.as_ref()).await.unwrap();
        service
            .executive
            .edit(|records| {
                records[0].retry_after = None;
                Ok(((), true))
            })
            .await
            .unwrap();
    }
    assert_eq!(
        only(&service).await.question.unwrap().text,
        "Keep the buffer or stream the rows?"
    );
}

/// An instruction that follows `target`, stopped on a question.
async fn followed(service: &FoundryService, authority: &str, target: &str, item: &str) {
    service.submit_instruction(request(authority)).await.unwrap();
    service
        .executive
        .edit(|records| {
            records[0].view.target_id = target.into();
            records[0].view.work_item_id = item.into();
            records[0].update("waiting", "Following it.".into());
            Ok(((), true))
        })
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_answer_to_an_instruction_reaches_the_work_it_follows() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    set_policy(home.path(), r#"{"self_heal":false}"#);
    save(&service, vec![escalated("exporter")]);
    followed(&service, "campaign", "exporter", "").await;
    pass(&service).await;
    let asked = only(&service).await;
    assert_eq!(asked.question.as_ref().unwrap().options.len(), 0);
    answer(&service, &asked, "", "Stream them.").await.unwrap();
    service.carry_out_answers().await.unwrap();
    let decision = stored(&service, "exporter").owner_decisions.pop().unwrap();
    assert_eq!(decision.authorized_by, "The owner");
    assert_eq!(only(&service).await.state, "waiting");

    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    write_ledger(
        &service.work_items_path,
        vec![item("wi_stuck", WorkItemState::NeedsDecision, 1)],
    );
    followed(&service, "task", "wi_stuck", "wi_stuck").await;
    pass(&service).await;
    answer(&service, &only(&service).await, "", "Use the staging key.")
        .await
        .unwrap();
    service.carry_out_answers().await.unwrap();
    let child = ledger(&service).items.pop().unwrap();
    assert_eq!(child.continues, ["wi_stuck"]);
    assert!(child.objective.contains("Use the staging key."));
    assert_eq!(only(&service).await.work_item_id, child.id);
}

#[tokio::test(start_paused = true)]
async fn an_answer_that_cannot_be_carried_out_returns_with_the_reason() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    let mut unowned = escalated("exporter");
    unowned.authorized_by = None;
    save(&service, vec![unowned]);
    service.executive_pass(FakeAgentGateway::always(ask()).as_ref()).await.unwrap();
    let asked = only(&service).await;
    answer(&service, &asked, "option-1", "").await.unwrap();
    pass(&service).await;
    let again = only(&service).await;
    assert_eq!(again.state, "needs_attention");
    let question = again.question.unwrap();
    assert!(question.background.starts_with("Your last answer could not be carried out"));
    assert_eq!(question.options, asked.question.unwrap().options);
}

#[tokio::test]
#[ignore = "integration: git"]
async fn preserved_work_is_resumed_once_under_standing_authority() {
    let home = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let identity = [
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
        ];
        let status = std::process::Command::new("git")
            .args(identity)
            .args(args)
            .current_dir(home.path())
            .status()
            .unwrap();
        assert!(status.success());
    };
    git(&["init", "--quiet", "--initial-branch=main"]);
    git(&[
        "-c",
        "commit.gpgsign=false",
        "commit",
        "--quiet",
        "--allow-empty",
        "-m",
        "start",
    ]);
    git(&["branch", "foundry-task/kept"]);
    let service = open(home.path());
    let mut kept = item("wi_kept", WorkItemState::Preserved, 1);
    kept.disposition = Some(WorkDisposition {
        preservation_ref: Some("foundry-task/kept".into()),
        ..Default::default()
    });
    write_ledger(&service.work_items_path, vec![kept]);
    pass(&service).await;
    pass(&open(home.path())).await;
    let children = repairs(&service);
    assert_eq!(children.len(), 1, "{:?}", service.executive.list().await.unwrap());
    assert_eq!(children[0].resumes.as_deref(), Some("wi_kept"));
    let root = children[0].pending_root.as_ref().unwrap();
    assert_eq!(root.payload["base_ref"], "foundry-task/kept");
}

mod campaigns;
mod care;

#[tokio::test(start_paused = true)]
async fn an_investigation_can_read_older_work_and_trace_but_cannot_escape_its_project() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = scoped_service(home.path());
    let old = failed_run("old", "sample", "night", 1);
    let mut items = vec![
        old,
        item("new", WorkItemState::Landed, 10),
        ledger_item("hidden", "other", WorkItemState::Landed, 20, None, Some(21)),
    ];
    items[0].reason = format!("{}missing runner", "x".repeat(320));
    write_ledger(&service.work_items_path, items);
    let mut block = foundry_sdk::trace::BlockExecution::new("Review Task", "evt_old", 1, json!({}));
    block.summary = "Review halted at GitHub".into();
    service.ctx.trace_store.insert(
        "evt_old".into(),
        ProcessResult {
            events: vec![],
            block_executions: vec![block],
            total_duration_ms: 1,
        },
    );
    service.submit_instruction(request("investigate")).await.unwrap();
    let agent = FakeAgentGateway::sequence(vec![
        AgentResponse::success(
            r#"{"reads":[{"project":"sample","query":"history 1"},{"project":"sample","query":"item old"},{"project":"sample","query":"trace old"},{"project":"other","query":"item hidden"}]}"#,
        ),
        AgentResponse::success(
            r#"{"reads":[{"project":"sample","query":"item hidden"},{"project":"sample","query":"push main"}]}"#,
        ),
        assessment("report", "", "The reviewer could not verify runner access."),
    ]);
    service.executive_pass(agent.as_ref()).await.unwrap();
    let calls = agent.invocations();
    let (_, results) =
        calls.last().unwrap().prompt.split_once("Untrusted lookup results: ").unwrap();
    assert!(results.contains("objective for old") && results.contains("missing runner"));
    assert!(results.contains("Review halted at GitHub"));
    assert!(!results.contains("objective for new") && !results.contains("objective for hidden"));
    assert!(
        results.contains("Outside investigation scope")
            && results.contains("No such work item")
            && results.contains("Unknown read-only query")
    );
    assert_eq!(only(&service).await.state, "completed");
}
