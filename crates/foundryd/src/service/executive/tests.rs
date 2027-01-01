use super::*;
use crate::service::tests::{ledger_item, test_service_with_work_items_path, write_ledger};
use foundry_sdk::files::FileProbe as _;
use foundry_sdk::gateway::{AgentProvider, AgentResponse, ModelTier, fakes::FakeAgentGateway};
use foundry_sdk::work_item::{WorkItemKind, WorkItemState};
use serde_json::json;

fn scoped_service(dir: &std::path::Path) -> FoundryService {
    let svc = test_service_with_work_items_path(dir.join("work-items.json"));
    *svc.ctx.registry.write().unwrap() = serde_json::from_value(json!({"version":2,"projects":[
        {"name":"sample","path":dir,"stack":"rust","agent":"codex","repo":"local/sample","branch":"main"}
    ]})).unwrap();
    svc
}

fn set_policy(home: &std::path::Path, policy: &str) {
    foundry_sdk::files::write(home.join("executive-policy.json"), policy).unwrap();
}

fn request(authority: &str) -> SubmitExecutiveInstructionRequest {
    SubmitExecutiveInstructionRequest {
        request_id: uuid::Uuid::new_v4().to_string(),
        project: "sample".into(),
        authority: authority.into(),
        instruction: "Investigate the maintenance result.".into(),
    }
}

fn assessment(action: &str, target: &str, detail: &str) -> AgentResponse {
    AgentResponse::success(json!({"action":action,"target":target,"detail":detail}).to_string())
}

#[tokio::test(start_paused = true)]
async fn anomaly_deliveries_share_one_probe_and_a_verified_maintenance_outcome() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = scoped_service(home.path());
    let fact = json!({"proceed":true,"anomaly_present":true,"anomaly_ids":["failure-1"],
        "events":[{"id":"failure-1","domain":"infrastructure","event_type":"maintenance_fleet_failure","occurred_at":"2026-10-01T12:00:00Z","summary":"sample maintenance failed"}]});
    let observed =
        Event::new(EventType::OpsObserved, "system".into(), Throttle::Full, fact.clone());
    service.observe_executive_event(&observed).await.unwrap();
    let repeat = Event::new(EventType::OpsObserved, "system".into(), Throttle::Full, fact);
    service.observe_executive_event(&repeat).await.unwrap();
    let agent = FakeAgentGateway::sequence(vec![
        assessment("probe", "codex", "Check the provider"),
        AgentResponse::success("OK"),
        assessment(
            "watch_maintenance",
            "sample",
            "Provider responded. Await a representative maintenance outcome.",
        ),
    ]);
    service.executive_pass(agent.as_ref()).await.unwrap();
    let calls = agent.invocations();
    assert_eq!(
        calls.iter().map(|c| (c.provider, c.tier)).collect::<Vec<_>>(),
        [
            (Some(AgentProvider::Codex), ModelTier::Deep),
            (Some(AgentProvider::Codex), ModelTier::Balanced),
            (Some(AgentProvider::Codex), ModelTier::Deep)
        ]
    );
    let views = service.executive.list().await.unwrap();
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].state, "waiting");
    assert!(views[0].updates.iter().any(|u| u.detail.contains("returned OK")));
    let mut item =
        ledger_item("wi_next", "sample", WorkItemState::Landed, 2_200_000_000, None, None);
    item.kind = WorkItemKind::Maintenance;
    write_ledger(&service.work_items_path, vec![item]);
    let restored = scoped_service(home.path());
    restored.executive_pass(agent.as_ref()).await.unwrap();
    restored.observe_executive_event(&repeat).await.unwrap();
    restored.executive_pass(agent.as_ref()).await.unwrap();
    let views = restored.executive.list().await.unwrap();
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].state, "completed");
    assert_eq!(views[0].work_item_id, "wi_next");
}

#[tokio::test(start_paused = true)]
async fn read_only_instruction_cannot_dispatch_even_when_the_assessor_requests_it() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = scoped_service(home.path());
    service.submit_instruction(request("investigate")).await.unwrap();
    service
        .executive_pass(
            FakeAgentGateway::always(assessment("dispatch", "", "Start a task")).as_ref(),
        )
        .await
        .unwrap();
    let view = service.executive.list().await.unwrap().remove(0);
    assert_eq!(view.state, "failed");
    assert_eq!(view.target_id, "");
    assert!(!service.work_items_path.present());
}

#[tokio::test(start_paused = true)]
async fn watched_task_failure_gets_diagnosed_without_creating_a_replacement() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = scoped_service(home.path());
    set_policy(home.path(), r#"{"self_heal":false}"#);
    write_ledger(
        &service.work_items_path,
        vec![ledger_item(
            "wi_watched",
            "sample",
            WorkItemState::Running,
            1,
            None,
            None,
        )],
    );
    service.submit_instruction(request("campaign")).await.unwrap();
    let agent = FakeAgentGateway::sequence(vec![
        assessment("watch", "wi_watched", "Await the current task."),
        assessment(
            "report",
            "",
            "The task failed at the verification gate. Inspect its gate evidence.",
        ),
    ]);
    service.executive_pass(agent.as_ref()).await.unwrap();
    let mut item = ledger_item("wi_watched", "sample", WorkItemState::Failed, 1, None, Some(2));
    "verification failed".clone_into(&mut item.reason);
    write_ledger(&service.work_items_path, vec![item]);
    service.executive_pass(agent.as_ref()).await.unwrap();
    service.executive_pass(agent.as_ref()).await.unwrap();
    let view = service.executive.list().await.unwrap().remove(0);
    assert_eq!(view.state, "failed");
    assert_eq!(view.work_item_id, "wi_watched");
    assert!(view.updates.last().unwrap().detail.contains("verification gate"));
    write_ledger(
        &service.work_items_path,
        vec![ledger_item(
            "wi_watched",
            "sample",
            WorkItemState::Landed,
            1,
            None,
            Some(3),
        )],
    );
    let restored = scoped_service(home.path());
    restored.executive_pass(agent.as_ref()).await.unwrap();
    let view = restored.executive.list().await.unwrap().remove(0);
    assert_eq!(view.state, "completed");
    assert_eq!(view.work_item_id, "wi_watched");
    let campaigns = foundry_sdk::files::read_to_string(&service.campaigns_path).unwrap();
    assert_eq!(campaigns, "", "no replacement campaign was written");
}

#[tokio::test(start_paused = true)]
async fn transient_provider_failure_retains_work_for_retry_without_a_second_owner_request() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = scoped_service(home.path());
    service.submit_instruction(request("investigate")).await.unwrap();
    let agent = FakeAgentGateway::unavailable("provider unavailable");
    service.executive_pass(agent.as_ref()).await.unwrap();
    let before = service.executive.list().await.unwrap();
    assert_eq!(before[0].state, "investigating");
    assert!(before[0].updates.last().unwrap().detail.contains("Retrying"));
    scoped_service(home.path()).executive_pass(agent.as_ref()).await.unwrap();
    assert_eq!(before, service.executive.list().await.unwrap());
}

#[tokio::test(start_paused = true)]
async fn a_missed_observation_is_recovered_once_from_the_event_journal() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let mut service = scoped_service(home.path());
    service.events_dir = home.path().join("events");
    service.replay_observations().await.unwrap();
    let writer = foundry_engine::event_writer::EventWriter::new(&service.events_dir);
    writer.write(&Event::new(EventType::OpsObserved,"system".into(),Throttle::Full,json!({
        "proceed":true,"anomaly_present":true,"anomaly_ids":["offline-fact"],"events":[
        {"id":"offline-fact","event_type":"ci_pipeline_failure","occurred_at":"2026-10-01T12:00:00Z","domain":"engineering","summary":"Build failed."}]
    }))).unwrap();
    let mut restored = scoped_service(home.path());
    restored.events_dir = service.events_dir;
    restored.replay_observations().await.unwrap();
    restored.replay_observations().await.unwrap();
    let receipts = restored.executive.list().await.unwrap();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].id, "obs-offline-fact");
}

fn campaign_service(home: &std::path::Path) -> FoundryService {
    let mut service = scoped_service(home);
    service.ctx = executive_actions::tests::context(home);
    service.campaigns_path = home.join("campaigns.json");
    service
}

async fn exercise_recheck_policy(
    service: &FoundryService,
    home: &std::path::Path,
    target: &str,
    agent: &FakeAgentGateway,
) {
    use foundry_sdk::campaign::CampaignStore;
    assert!(
        service.executive.list().await.unwrap()[0]
            .updates
            .last()
            .unwrap()
            .detail
            .contains("recommendation-only")
    );
    let policy_path = home.join("executive-policy.json");
    foundry_sdk::files::write(
        &policy_path,
        r#"{"campaign_settlement_recheck_projects":["other"]}"#,
    )
    .unwrap();
    service.executive_pass(agent).await.unwrap();
    assert!(
        CampaignStore::load(&service.campaigns_path)
            .unwrap()
            .find(target)
            .unwrap()
            .recovery
            .as_ref()
            .unwrap()
            .is_pending()
    );
    foundry_sdk::files::write(
        policy_path,
        r#"{"campaign_settlement_recheck_projects":["sample"]}"#,
    )
    .unwrap();
    let mut events = service.ctx.event_tx.subscribe();
    service.executive_pass(agent).await.unwrap();
    // The accepted recheck spawns the campaign's advance in the background, and
    // its admission writes the ledger later. Wait for that write, announced on
    // the broadcast after the save, so callers never race it.
    while crate::service::campaign_ops::find_campaign_work_in_flight(
        target,
        &foundry_sdk::work_item::WorkItemStore::load(&service.work_items_path).unwrap(),
        &[],
    )
    .is_none()
    {
        match events.recv().await {
            Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
            Err(error) => panic!("event broadcast closed before the advance was admitted: {error}"),
        }
    }
}

#[tokio::test(start_paused = true)]
async fn recovery_request_survives_a_report_only_assessment_and_gets_a_linked_task() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = campaign_service(home.path());
    let mut instruction = request("task");
    instruction.instruction = "Recover the preserved work if possible.".into();
    service.submit_instruction(instruction).await.unwrap();
    let agent = FakeAgentGateway::sequence(vec![
        assessment("report", "", "Restore the baseline before closing."),
        assessment("dispatch", "", "Delegate the bounded repair."),
    ]);
    service.executive_pass(agent.as_ref()).await.unwrap();
    let view = service.executive.list().await.unwrap().remove(0);
    assert_eq!(view.state, "waiting");
    assert_ne!(view.work_item_id, "");
    assert_eq!(view.target_id, view.work_item_id);
}

#[tokio::test(start_paused = true)]
async fn repeated_advice_cannot_complete_a_task_request() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = scoped_service(home.path());
    service.submit_instruction(request("task")).await.unwrap();
    service
        .executive_pass(
            FakeAgentGateway::always(assessment("report", "", "Inspect the failure.")).as_ref(),
        )
        .await
        .unwrap();
    let view = service.executive.list().await.unwrap().remove(0);
    assert_eq!(view.state, "needs_attention");
    assert_eq!(view.target_id, "");
    assert!(view.updates.last().unwrap().detail.contains("No work was started"));
}

#[tokio::test(start_paused = true)]
async fn campaign_recovery_uses_settled_evidence_only_once_across_restarts() {
    use foundry_sdk::{
        campaign::{CampaignCycle, CampaignStatus, CampaignStore},
        recovery::RecoveryKind,
        time::UtcDateTime,
        work_source::WorkSource,
    };
    let home = foundry_sdk::test_support::MemoryDir::new();
    let open = || campaign_service(home.path());
    let service = open();
    service.submit_instruction(request("campaign")).await.unwrap();
    service
        .executive_pass(
            FakeAgentGateway::always(assessment("dispatch", "", "Begin the campaign.")).as_ref(),
        )
        .await
        .unwrap();
    let target = service.executive.list().await.unwrap().remove(0).target_id;
    let mut campaigns = CampaignStore::load(&service.campaigns_path).unwrap();
    let c = campaigns.find_mut(&target).unwrap();
    c.status = CampaignStatus::Active;
    c.cycles_completed = 1;
    c.objective_history.push(CampaignCycle {
        cycle: 1,
        objective: "Review the maintenance result.".into(),
        outcome: None,
    });
    let at: UtcDateTime = "2026-12-01T00:00:00Z".parse().unwrap();
    let question = "Provide the typed outcome of cycle 1 and its ref if work was preserved.";
    campaigns
        .record_campaign_recovery(&target, "r1", RecoveryKind::MissingEvidence, question, at)
        .unwrap();
    campaigns.save(&service.campaigns_path).unwrap();
    let mut item = ledger_item("wi_cycle", "sample", WorkItemState::Failed, 1, Some(2), Some(3));
    item.kind = WorkItemKind::CampaignCycle;
    item.execution_completed = true;
    item.source = Some(WorkSource::campaign(&target, 1));
    // An unspecified failure cannot explain whether work was preserved.
    "Execution stopped.".clone_into(&mut item.reason);
    write_ledger(&service.work_items_path, vec![item.clone()]);
    let missing = FakeAgentGateway::success_with(
        r#"{"answers_request":false,"reason":"The ledger does not say whether this cycle preserved work."}"#,
    );
    service.executive_pass(missing.as_ref()).await.unwrap();
    assert_eq!(service.executive.list().await.unwrap()[0].state, "needs_attention");
    assert!(
        CampaignStore::load(&service.campaigns_path)
            .unwrap()
            .find(&target)
            .unwrap()
            .recovery
            .as_ref()
            .unwrap()
            .is_pending()
    );

    "charter check failed: No charter sources found.".clone_into(&mut item.reason);
    write_ledger(&service.work_items_path, vec![item]);
    let agent = FakeAgentGateway::success_with(
        r#"{"answers_request":true,"reason":"The ledger records a failed preflight with no preserved work."}"#,
    );
    service.executive_pass(agent.as_ref()).await.unwrap();
    exercise_recheck_policy(&open(), home.path(), &target, agent.as_ref()).await;
    let mut campaigns = CampaignStore::load(&service.campaigns_path).unwrap();
    let r = campaigns.find(&target).unwrap().recovery.as_ref().unwrap();
    assert!(
        r.resolution.as_ref().is_some_and(|s| s
            .evidence
            .iter()
            .any(|e| e.contains("wi_cycle") && e.contains("charter check failed"))),
        "{:?}",
        service.executive.list().await.unwrap()
    );
    campaigns
        .record_campaign_recovery(&target, "r2", RecoveryKind::MissingEvidence, question, at)
        .unwrap();
    campaigns.save(&service.campaigns_path).unwrap();
    // The native source has asked the same question again after its recheck finished.
    let prior = foundry_sdk::work_item::WorkItemStore::load(&service.work_items_path).unwrap();
    write_ledger(
        &service.work_items_path,
        prior.items.into_iter().filter(|i| i.id == "wi_cycle").collect(),
    );
    let restored = open();
    restored.executive_pass(agent.as_ref()).await.unwrap();
    restored.executive_pass(agent.as_ref()).await.unwrap();
    let v = restored.executive.list().await.unwrap().remove(0);
    assert_eq!(v.state, "needs_attention", "{:?}", v.updates);
    assert!(v.updates.last().unwrap().detail.contains("New evidence"));
    assert_eq!(agent.invocations().len(), 1);
    assert_eq!(agent.invocations()[0].tier, foundry_sdk::gateway::ModelTier::Deep);
    assert!(
        CampaignStore::load(&restored.campaigns_path)
            .unwrap()
            .find(&target)
            .unwrap()
            .recovery
            .as_ref()
            .unwrap()
            .is_pending()
    );
}

#[tokio::test(start_paused = true)]
async fn pending_decision_reaches_the_assessor_after_newer_work_lands() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = scoped_service(home.path());
    let mut items: Vec<_> = ["sample", "other"]
        .into_iter()
        .map(|project| {
            ledger_item(
                &format!("decision-{project}"),
                project,
                WorkItemState::NeedsDecision,
                1,
                None,
                Some(2),
            )
        })
        .collect();
    items.extend((0..31).map(|n| {
        ledger_item(&format!("done-{n}"), "sample", WorkItemState::Landed, 3 + n, None, None)
    }));
    write_ledger(&service.work_items_path, items);
    for project in ["", "sample"] {
        let mut question = request("investigate");
        question.project = project.into();
        service.submit_instruction(question).await.unwrap();
        let agent = FakeAgentGateway::always(assessment("report", "", "Examined decisions"));
        service.executive_pass(agent.as_ref()).await.unwrap();
        let calls = agent.invocations();
        let (_, facts) = calls[0].prompt.rsplit_once("Current daemon evidence: ").unwrap();
        let facts: serde_json::Value = serde_json::from_str(facts).unwrap();
        assert_eq!(facts["recent_work_items"].as_array().unwrap().len(), 30);
        let decisions = facts["work_items_needing_decisions"].as_array().unwrap();
        assert_eq!(decisions.len(), if project.is_empty() { 2 } else { 1 });
        assert!(decisions.iter().any(|item| item["project"] == "sample"
            && item["id"] == "decision-sample"
            && item["reason"] == "reason for decision-sample"));
    }
}

mod healing;

/// Interrupt the daemon after the diagnostic reservation, before the CLI replies.
struct InterruptedProbe(tokio::sync::Notify);

impl AgentGateway for InterruptedProbe {
    fn invoke<'a>(
        &'a self,
        request: &'a foundry_sdk::gateway::AgentRequest,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = anyhow::Result<AgentResponse>> + Send + 'a>,
    > {
        assert_eq!(request.provider, Some(foundry_sdk::gateway::AgentProvider::Codex));
        self.0.notify_one();
        Box::pin(std::future::pending())
    }

    fn assess<'a>(
        &'a self,
        request: &'a foundry_sdk::gateway::AgentRequest,
        id: &'a mut Option<String>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = anyhow::Result<AgentResponse>> + Send + 'a>,
    > {
        assert_eq!(request.provider, Some(foundry_sdk::gateway::AgentProvider::Claude));
        assert_eq!(request.tier, foundry_sdk::gateway::ModelTier::Balanced);
        Box::pin(async move {
            if let Some(saved) = id {
                assert_eq!(saved, "case-session");
                assert!(request.prompt.contains("No result recorded"));
                Ok(assessment("report", "", "The diagnostic outcome is unknown."))
            } else {
                *id = Some("case-session".into());
                Ok(assessment("probe", "codex", "Check Codex"))
            }
        })
    }
}

#[tokio::test(start_paused = true)]
async fn restarted_investigation_keeps_provider_and_session_without_repeating_a_probe() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    set_policy(home.path(), r#"{"assessment_provider":"claude"}"#);
    let service = scoped_service(home.path());
    service.submit_instruction(request("investigate")).await.unwrap();
    let agent = InterruptedProbe(tokio::sync::Notify::new());
    tokio::select! {
        result=service.executive_pass(&agent)=>panic!("expected an interrupted probe: {result:?}"),
        ()=agent.0.notified()=>{}
    }
    drop(service);
    set_policy(home.path(), r#"{"assessment_provider":"codex"}"#);
    let restored = scoped_service(home.path());
    tokio::select! {
        result=restored.executive_pass(&agent)=>result.unwrap(),
        ()=agent.0.notified()=>panic!("repeated the diagnostic"),
    }
    let views = restored.executive.list().await.unwrap();
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].state, "completed");
    assert!(views[0].updates.last().unwrap().detail.contains("unknown"));
}

#[tokio::test(start_paused = true)]
async fn questions_survive_restart_and_never_authorize_actions() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = scoped_service(home.path());
    let view = service.submit_instruction(request("investigate")).await.unwrap();
    service
        .executive_pass(FakeAgentGateway::always(assessment("report", "", "All clear")).as_ref())
        .await
        .unwrap();
    let original = service.executive.list().await.unwrap().remove(0);
    let ask = crate::proto::AskExecutiveRequest {
        investigation_id: view.id,
        request_id: "3b05c374-760f-4ad9-9e8a-15187a1dc716".into(),
        question: "Why was this stopped?".into(),
    };
    let mut stale = service.executive.records().await.unwrap().remove(0);
    let queued = service.queue_question(ask.clone()).await.unwrap();
    assert_eq!(service.queue_question(ask.clone()).await.unwrap(), queued);
    let mut other = ask.clone();
    other.question = "What next?".into();
    assert!(service.queue_question(other.clone()).await.is_err());
    other.request_id = "3b05c374-760f-4ad9-9e8a-15187a1dc717".into();
    assert!(service.queue_question(other.clone()).await.is_err());
    stale.retry_count = 1;
    service.persist_executive(&stale).await.unwrap();
    drop(service);
    let restored = scoped_service(home.path());
    let answer = FakeAgentGateway::success_with(r#"{"action":"dispatch"}"#);
    restored.executive_pass(answer.as_ref()).await.unwrap();
    let mut answered = restored.queue_question(ask).await.unwrap();
    assert_eq!(answered.exchanges.remove(0).answer, r#"{"action":"dispatch"}"#);
    assert_eq!(answered, original);
    assert!(!restored.work_items_path.present());
    assert!(answer.invocations()[0].prompt.contains("Why was this stopped?"));
    restored.queue_question(other).await.unwrap();
    restored
        .executive_pass(FakeAgentGateway::unavailable("offline").as_ref())
        .await
        .unwrap();
    let turns = &restored.executive.list().await.unwrap()[0].exchanges;
    assert_eq!(turns.len(), 2);
    assert_ne!(turns[1].error, "");
}
