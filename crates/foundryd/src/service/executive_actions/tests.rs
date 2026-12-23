#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::{
    trace_store::TraceStore, work_admission::DurableWorkAdmission,
    workflow_tracker::WorkflowTracker,
};
use foundry_blocks::trace_writer::TraceWriter;
use foundry_engine::{engine::Engine, event_writer::EventWriter};
use foundry_sdk::files::FileProbe as _;
use foundry_sdk::{pacing::PacingPaths, registry::Registry};
use std::{
    sync::{Arc, RwLock},
    time::Duration,
};
use tokio::sync::broadcast;

pub(in crate::service) fn context(home: &Path) -> RuntimeContext {
    let registry: Registry = serde_json::from_value(json!({"version":2,"projects":[{
        "name":"sample","path":home,"stack":"rust","agent":"codex","repo":"local/sample","branch":"main"}]})).unwrap();
    let registry = Arc::new(RwLock::new(registry));
    let (event_tx, _) = broadcast::channel(64);
    let writer = Arc::new(EventWriter::new(home.join("events")));
    let trace_writer = Arc::new(TraceWriter::new(home.join("traces").to_str().unwrap()));
    let admission = DurableWorkAdmission::new(
        home.join("work-items.json"),
        registry.clone(),
        PacingPaths {
            limits: home.join("pacing.json"),
            state: home.join("pacing-state.json"),
        },
        event_tx.clone(),
        writer.clone(),
        trace_writer.clone(),
    );
    RuntimeContext {
        engine: Arc::new(
            Engine::new()
                .with_event_writer(writer)
                .with_event_broadcaster(event_tx.clone())
                .with_work_admission(Arc::new(admission)),
        ),
        trace_store: Arc::new(TraceStore::with_trace_writer(
            Duration::from_secs(60),
            trace_writer.clone(),
        )),
        workflow_tracker: Arc::new(WorkflowTracker::new()),
        registry,
        trace_writer,
        event_tx,
    }
}

fn request(kind: &str) -> Delegation {
    Delegation {
        origin: "Executive instruction with operator scope".into(),
        project: "sample".into(),
        kind: kind.into(),
        objective: "Check the sample deliverable, preserving the manifest.".into(),
        name: "executive-sample".into(),
        trace: "1234567812344678b234567812345678".into(),
    }
}

#[tokio::test]
async fn cancelled_operator_task_remains_cancelled_after_restart_and_submission_replay() {
    let tmp = foundry_sdk::test_support::MemoryDir::new();
    let path = tmp.path().join("campaigns.json");
    let ledger = tmp.path().join("work-items.json");
    let req = request("task");
    let ctx = context(tmp.path());
    let id = req.admit(&path, &ledger, &ctx).unwrap();
    let store = work_item_ops::load_store(&ledger).unwrap();
    let item = store.find(&id).unwrap();
    assert_eq!(item.objective, req.objective);
    assert_eq!(item.pending_root.as_ref().unwrap().payload["agent_provider"], "codex");
    assert_eq!(child_state(&path, &ledger, "task", &id).unwrap().0, "waiting");
    work_item_ops::cancel_item(
        &ledger,
        &path,
        &ctx,
        id.clone(),
        "operator withdrew this request".into(),
        "test operator".into(),
        false,
    )
    .await
    .unwrap();
    let restarted = context(tmp.path());
    assert_eq!(req.admit(&path, &ledger, &restarted).unwrap(), id);
    let (state, evidence) = child_state(&path, &ledger, "task", &id).unwrap();
    assert_eq!(state, "failed");
    assert!(evidence.contains("operator withdrew this request"));
    assert_eq!(work_item_ops::load_store(&ledger).unwrap().items.len(), 1);
}

#[tokio::test]
async fn campaign_and_initiative_replays_keep_one_bounded_source_and_one_admission() {
    for kind in ["campaign", "initiative"] {
        let tmp = foundry_sdk::test_support::MemoryDir::new();
        let path = tmp.path().join("campaigns.json");
        let ledger = tmp.path().join("work-items.json");
        let req = request(kind);
        let id = req.admit(&path, &ledger, &context(tmp.path())).unwrap();
        assert_eq!(req.admit(&path, &ledger, &context(tmp.path())).unwrap(), id);
        let store = CampaignStore::load(&path).unwrap();
        assert_eq!(store.campaigns.len(), 1);
        assert_eq!(store.campaigns[0].budget.max_cycles, CYCLE_BUDGET);
        assert_eq!(store.campaigns[0].authorized_by.as_ref(), Some(&req.origin));
        let work = work_item_ops::load_store(&ledger).unwrap();
        assert_eq!(work.items.len(), 1);
        let root = work.items[0].pending_root.as_ref().unwrap();
        if kind == "initiative" {
            let i = store.find_initiative(&id).unwrap();
            assert_eq!(i.projects, ["sample"]);
            assert_eq!(i.members[0].name, store.campaigns[0].name);
            assert_eq!(i.budget.max_cycles, CYCLE_BUDGET);
            assert!(i.steering_enabled);
            assert_eq!(root.event_type, EventType::InitiativeAdvanceRequested);
        } else {
            assert_eq!(root.event_type, EventType::CampaignAdvanceRequested);
        }
        assert_eq!(child_state(&path, &ledger, kind, &id).unwrap().0, "waiting");
    }
}

#[test]
fn missing_project_or_read_only_authority_creates_no_source_or_work() {
    let tmp = foundry_sdk::test_support::MemoryDir::new();
    let path = tmp.path().join("campaigns.json");
    let ledger = tmp.path().join("work-items.json");
    let ctx = context(tmp.path());
    let req = request("investigate");
    assert_eq!(
        req.admit(&path, &ledger, &ctx).unwrap_err().code(),
        tonic::Code::InvalidArgument
    );
    let mut req = request("initiative");
    req.project = "system".into();
    assert_eq!(
        req.admit(&path, &ledger, &ctx).unwrap_err().code(),
        tonic::Code::FailedPrecondition
    );
    assert!(!path.present());
    assert!(!ledger.present());
}

#[test]
fn unreviewed_cycle_failure_reaches_its_campaign_and_initiative_until_work_resumes() {
    use foundry_sdk::{
        campaign::CampaignCycle,
        time::UtcDateTime,
        work_item::{WorkItem, WorkItemSpec, WorkLane},
        work_source::WorkSource,
    };
    let home = foundry_sdk::test_support::MemoryDir::new();
    let path = home.path().join("campaigns.json");
    let ledger = home.path().join("work-items.json");
    let req = request("initiative");
    req.ensure_source(&path, &context(home.path())).unwrap();
    let mut store = CampaignStore::load(&path).unwrap();
    let campaign = &mut store.campaigns[0];
    let name = campaign.name.clone();
    campaign.status = CampaignStatus::Active;
    campaign.cycles_completed = 2;
    campaign.objective_history.push(CampaignCycle {
        cycle: 2,
        objective: req.objective.clone(),
        outcome: None,
    });
    store.save(&path).unwrap();
    let at: UtcDateTime = "2026-12-01T00:00:00Z".parse().unwrap();
    let cycle_item = |cycle: u64, campaign: &str| {
        // Initiative dispatches carry the initiative source. The admitted root
        // records which member and cycle actually owns the ledger item.
        let root = Event::new(
            EventType::ExecutionRequested,
            "sample".into(),
            Throttle::Full,
            json!({"workflow":"task","campaign":campaign,"campaign_cycle":cycle,"prompt":req.objective}),
        );
        WorkItem::queued(
            WorkItemSpec {
                project: "sample".into(),
                objective: req.objective.clone(),
                kind: WorkItemKind::CampaignCycle,
                lane: WorkLane::Campaign,
                origin: "operator".into(),
                trace_id: None,
            },
            root,
            at,
        )
        .with_source(Some(WorkSource::initiative(&req.name, cycle)))
    };
    let mut ledger_store = WorkItemStore::default();
    for (cycle, member) in [(1, name.as_str()), (2, "other-member")] {
        let mut other = cycle_item(cycle, member);
        other.settle_failed("irrelevant failure", at);
        ledger_store.upsert(other);
    }
    ledger_store.save(&ledger).unwrap();
    assert_eq!(child_state(&path, &ledger, "campaign", &name).unwrap().0, "waiting");

    let mut current = cycle_item(2, &name);
    current.settle_failed("charter check failed", at);
    let id = current.id.clone();
    ledger_store.upsert(current);
    ledger_store.save(&ledger).unwrap();
    for (kind, target) in [("initiative", &req.name), ("campaign", &name)] {
        let (state, evidence) = child_state(&path, &ledger, kind, target).unwrap();
        assert_eq!(state, "failed");
        assert!(evidence.contains(&id));
        assert!(evidence.contains("charter check failed"));
    }

    ledger_store.upsert(cycle_item(2, &name));
    ledger_store.save(&ledger).unwrap();
    for (kind, target) in [("initiative", &req.name), ("campaign", &name)] {
        assert_eq!(child_state(&path, &ledger, kind, target).unwrap().0, "waiting");
    }
}

#[test]
fn campaign_and_initiative_wait_for_the_exact_stand_down_watch() {
    use foundry_sdk::{
        time::UtcDateTime,
        trunk_ci::{TrunkCiState, TrunkCiWatch, awaiting_reason},
        work_item::{WorkItem, WorkItemSpec, WorkLane},
    };
    let home = foundry_sdk::test_support::MemoryDir::new();
    let path = home.path().join("campaigns.json");
    let ledger = home.path().join("work-items.json");
    let req = request("initiative");
    req.ensure_source(&path, &context(home.path())).unwrap();
    let mut sources = CampaignStore::load(&path).unwrap();
    let member = sources.campaigns[0].name.clone();
    sources.campaigns[0].status = CampaignStatus::Active;
    sources.save(&path).unwrap();
    let at: UtcDateTime = "2026-12-01T00:00:00Z".parse().unwrap();
    let item = |kind, event, payload| {
        WorkItem::queued(
            WorkItemSpec {
                project: "sample".into(),
                objective: req.objective.clone(),
                kind,
                lane: WorkLane::Campaign,
                origin: "test".into(),
                trace_id: None,
            },
            Event::new(event, "sample".into(), Throttle::Full, payload),
            at,
        )
    };
    let mut landed = item(
        WorkItemKind::CampaignCycle,
        EventType::ExecutionRequested,
        json!({"campaign":member}),
    );
    landed.settle_landed("landed", at);
    let mut watch = TrunkCiWatch::pending("sandbox/sample", "main", "abcdef0123456", at);
    watch.detail = Some("GitHub returned HTTP 404".into());
    landed.ci = Some(watch);
    let mut advance = item(
        WorkItemKind::Workflow,
        EventType::CampaignAdvanceRequested,
        json!({"campaign":member}),
    );
    advance.settle_landed(&awaiting_reason("abcdef0123456", &landed.id), at);
    let mut items = WorkItemStore::default();
    items.upsert(landed.clone());
    items.upsert(advance.clone());
    items.save(&ledger).unwrap();
    let observe = |present: bool| {
        for (kind, target) in [("campaign", &member), ("initiative", &req.name)] {
            let (state, detail) = child_state(&path, &ledger, kind, target).unwrap();
            assert_eq!(state, "waiting");
            assert_eq!(detail.contains("GitHub returned HTTP 404"), present, "{detail}");
            assert_eq!(detail.contains(&landed.id), present, "{detail}");
        }
    };
    observe(true);
    items.find_mut(&landed.id).unwrap().ci.as_mut().unwrap().state = TrunkCiState::Passed;
    items.save(&ledger).unwrap();
    observe(false);
    items.upsert(landed.clone());
    advance.reason = awaiting_reason("abcdef0123456", "wi_another_item");
    items.upsert(advance);
    items.save(&ledger).unwrap();
    observe(false);
}
