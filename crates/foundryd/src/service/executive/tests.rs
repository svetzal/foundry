use super::*;
use crate::service::tests::{ledger_item, test_service_with_work_items_path, write_ledger};
use foundry_sdk::gateway::{AgentResponse, fakes::FakeAgentGateway};
use foundry_sdk::work_item::{WorkItemKind, WorkItemState};
use serde_json::json;

fn scoped_service(dir: &std::path::Path) -> FoundryService {
    let svc = test_service_with_work_items_path(dir.join("work-items.json"));
    *svc.ctx.registry.write().unwrap() = serde_json::from_value(json!({"version":2,"projects":[
        {"name":"sample","path":dir,"stack":"rust","agent":"codex","repo":"local/sample","branch":"main"}
    ]})).unwrap();
    svc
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

#[tokio::test]
async fn anomaly_deliveries_share_one_probe_and_a_verified_maintenance_outcome() {
    let home = tempfile::tempdir().unwrap();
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

#[tokio::test]
async fn read_only_instruction_cannot_dispatch_even_when_the_assessor_requests_it() {
    let home = tempfile::tempdir().unwrap();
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
    assert!(!service.work_items_path.exists());
}

#[tokio::test]
async fn watched_task_failure_gets_diagnosed_without_creating_a_replacement() {
    let home = tempfile::tempdir().unwrap();
    let service = scoped_service(home.path());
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
    assert!(!service.campaigns_path.exists());
}

#[tokio::test]
async fn transient_provider_failure_retains_work_for_retry_without_a_second_owner_request() {
    let home = tempfile::tempdir().unwrap();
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

#[tokio::test]
async fn a_missed_observation_is_recovered_once_from_the_event_journal() {
    let home = tempfile::tempdir().unwrap();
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
    std::fs::write(&policy_path, r#"{"campaign_settlement_recheck_projects":["other"]}"#).unwrap();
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
    std::fs::write(policy_path, r#"{"campaign_settlement_recheck_projects":["sample"]}"#).unwrap();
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

#[tokio::test]
async fn recovery_request_survives_a_report_only_assessment_and_gets_a_linked_task() {
    let home = tempfile::tempdir().unwrap();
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

#[tokio::test]
async fn repeated_advice_cannot_complete_a_task_request() {
    let home = tempfile::tempdir().unwrap();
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

#[tokio::test]
async fn campaign_recovery_uses_settled_evidence_only_once_across_restarts() {
    use foundry_sdk::{
        campaign::{CampaignCycle, CampaignStatus, CampaignStore},
        recovery::RecoveryKind,
        time::UtcDateTime,
        work_source::WorkSource,
    };
    let home = tempfile::tempdir().unwrap();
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

#[tokio::test]
async fn pending_decision_reaches_the_assessor_after_newer_work_lands() {
    let home = tempfile::tempdir().unwrap();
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

#[tokio::test]
async fn recorded_reconciliations_assess_two_findings_and_count_nineteen_repeats() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/executive-reconciliation.json"))
            .unwrap();
    let home = tempfile::tempdir().unwrap();
    let agent = FakeAgentGateway::always(assessment("report", "", "Evidence assessed."));
    for snapshot in fixture["reports"].as_array().unwrap() {
        let findings: Vec<_> = snapshot["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|id| &fixture["findings"][id.as_str().unwrap()])
            .collect();
        let mut event = reconciliation(&findings, true);
        event.id = snapshot["id"].as_str().unwrap().into();
        event.occurred_at = snapshot["at"].as_str().unwrap().parse().unwrap();
        let service = scoped_service(home.path());
        service.observe_executive_event(&event).await.unwrap();
        service.observe_executive_event(&event).await.unwrap();
        let digest = Event::new(
            EventType::OpsObserved,
            "system".into(),
            Throttle::Full,
            json!({
                "proceed":true, "anomaly_present":true, "anomaly_ids":[event.id],
                "events":[{"id":event.id,"domain":"infrastructure","event_type":"work_reconcile_anomaly",
                    "occurred_at":snapshot["at"],"summary":"The same reconciliation in the ops digest."}]
            }),
        );
        service.observe_executive_event(&digest).await.unwrap();
        service.executive_pass(agent.as_ref()).await.unwrap();
    }
    let views = scoped_service(home.path()).executive.list().await.unwrap();
    assert_eq!(views.len(), 2);
    assert_eq!(agent.invocations().len(), 2);
    let contract: serde_json::Value =
        serde_json::from_str(include_str!("../../../../../contracts/executive-v1.json")).unwrap();
    let sample = views.iter().find(|view| view.project == "sample-rs").unwrap();
    assert_eq!(json!(sample.finding), contract["replayed_finding"]);
    assert_eq!(views.iter().map(|v| v.finding.as_ref().unwrap().sightings - 1).sum::<u64>(), 19);
}

fn reconciliation(findings: &[&serde_json::Value], success: bool) -> Event {
    let report = foundry_sdk::payload::WorkReconcileCompletedPayload {
        success,
        findings: serde_json::from_value(json!(findings)).unwrap(),
        unresolved: findings.len(),
        ..Default::default()
    };
    Event::new(
        EventType::WorkReconcileCompleted,
        "system".into(),
        Throttle::Full,
        json!(report),
    )
}

#[tokio::test]
async fn changed_evidence_reassesses_and_verified_resolution_allows_recurrence() {
    let home = tempfile::tempdir().unwrap();
    let service = scoped_service(home.path());
    let agent = FakeAgentGateway::always(assessment("report", "", "Evidence assessed."));
    let mut finding = json!({"project":"sample","category":"unresolved","identity":"wi_sample","detail":"original"});
    let original = reconciliation(&[&finding], true);
    service.observe_executive_event(&original).await.unwrap();
    service.executive_pass(agent.as_ref()).await.unwrap();
    let mut stale = service.executive.records().await.unwrap().remove(0);
    let id = stale.view.id.clone();
    finding["detail"] = json!("changed");
    service
        .observe_executive_event(&reconciliation(&[&finding], true))
        .await
        .unwrap();
    stale.update("completed", "stale assessment".into());
    service.persist_executive(&stale).await.unwrap();
    service.executive_pass(agent.as_ref()).await.unwrap();
    service.observe_executive_event(&reconciliation(&[], false)).await.unwrap();
    let open = service.executive.list().await.unwrap().remove(0);
    assert_eq!(open.id, id);
    assert!(!open.finding.unwrap().resolved);
    assert!(open.instruction.contains("changed"));
    service.observe_executive_event(&reconciliation(&[], true)).await.unwrap();
    service.observe_executive_event(&original).await.unwrap();
    assert!(service.executive.list().await.unwrap()[0].finding.as_ref().unwrap().resolved);
    service
        .observe_executive_event(&reconciliation(&[&finding], true))
        .await
        .unwrap();
    service.executive_pass(agent.as_ref()).await.unwrap();
    let views = service.executive.list().await.unwrap();
    assert_eq!(views.len(), 2);
    assert_eq!(views[0].finding.as_ref().unwrap().previous_investigation, id);
    assert_eq!(agent.invocations().len(), 3);
}
