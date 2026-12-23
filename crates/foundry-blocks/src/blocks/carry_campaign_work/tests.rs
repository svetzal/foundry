use std::path::{Path, PathBuf};

use foundry_sdk::campaign::{
    Campaign, CampaignBudget, CampaignStatus, CampaignStore, DoneEvidence, Transition,
};
use foundry_sdk::event::{Event, EventType};
use foundry_sdk::payload::{
    CampaignCancelledPayload, CampaignTerminalPayload, WorkItemEventPayload,
};
use foundry_sdk::task_block::TaskBlock;
use foundry_sdk::throttle::Throttle;
use foundry_sdk::time::{SignedDuration, UtcDateTime};
use foundry_sdk::work_item::{
    WorkDisposition, WorkItem, WorkItemKind, WorkItemOperatorAction, WorkItemSpec, WorkItemState,
    WorkItemStore, WorkLane,
};
use foundry_sdk::work_source::WorkSource;

use super::{SettleCarriedCampaignWork, sweep_for};

const PROJECT: &str = "alpha";
const CAMPAIGN: &str = "transient-recovery";

fn start() -> UtcDateTime {
    UtcDateTime::parse_from_rfc3339("2026-10-10T00:00:00Z").unwrap()
}

/// A work item submitted `minutes` after `start()`, in `state`, preserving
/// `ref-<id>` when open.
fn item(id: &str, source: Option<WorkSource>, state: WorkItemState, minutes: i64) -> WorkItem {
    let mut item = WorkItem::dispatched(
        WorkItemSpec {
            project: PROJECT.into(),
            objective: format!("objective of {id}"),
            kind: if source.as_ref().is_some_and(|s| s.cycle.is_some()) {
                WorkItemKind::CampaignCycle
            } else {
                WorkItemKind::Task
            },
            lane: WorkLane::Campaign,
            origin: "campaign".into(),
            trace_id: Some(format!("{minutes:0>32}")),
        },
        start() + SignedDuration::from_mins(minutes),
    )
    .with_source(source);
    item.id = id.into();
    item.state = state;
    if state.is_open() {
        item.reason = format!("{} by its run", state.tag());
        item.settled_at = Some(start() + SignedDuration::from_mins(minutes + 1));
        item.disposition = Some(WorkDisposition {
            task_branch: Some(format!("foundry-task/{id}")),
            branch_cleanup: Vec::new(),
            verdict: Some("remainder".into()),
            landed_commit: None,
            preservation_ref: Some(format!("foundry-task/{id}")),
            worktree: Some(format!("/worktrees/{id}")),
            worktree_removed: Some(true),
        });
    }
    item
}

fn cycle(id: &str, number: u64, state: WorkItemState, minutes: i64) -> WorkItem {
    item(id, Some(WorkSource::campaign(CAMPAIGN, number)), state, minutes)
}

fn campaign(status: CampaignStatus) -> Campaign {
    Campaign {
        recovery: None,
        initiative: None,
        providers: foundry_sdk::gateway::StageProviders::default(),
        name: CAMPAIGN.into(),
        project: PROJECT.into(),
        mission: "recover from transient faults".into(),
        intent_refs: vec![],
        context_paths: vec![],
        done_evidence: vec![DoneEvidence::Review {
            statement: "recovered".into(),
        }],
        budget: CampaignBudget::default(),
        escalation: vec![],
        status,
        cycles_completed: 0,
        cycles_landed: 0,
        authorized_by: Some("owner".into()),
        agent_provider: None,
        last_run_event_id: None,
        owner_decisions: vec![],
        pending_run_result: None,
        objective_history: vec![],
        open_escalation: None,
        writable_repositories: vec![],
    }
}

struct Fixture {
    _dir: foundry_sdk::test_support::MemoryDir,
    ledger: PathBuf,
    campaigns: PathBuf,
}

impl Fixture {
    fn new(items: &[WorkItem], campaign: Campaign) -> Self {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let ledger = dir.path().join("work-items.json");
        let campaigns = dir.path().join("campaigns.json");
        WorkItemStore {
            version: 1,
            items: items.to_vec(),
        }
        .save(&ledger)
        .unwrap();
        CampaignStore {
            findings: vec![],
            initiatives: vec![],
            version: 1,
            campaigns: vec![campaign],
        }
        .save(&campaigns)
        .unwrap();
        Self {
            _dir: dir,
            ledger,
            campaigns,
        }
    }

    fn block(&self) -> SettleCarriedCampaignWork {
        SettleCarriedCampaignWork::new(self.ledger.clone(), self.campaigns.clone())
    }

    fn ledger(&self) -> WorkItemStore {
        WorkItemStore::load(&self.ledger).unwrap()
    }

    fn write_item(&self, item: &WorkItem) {
        let mut store = self.ledger();
        store.upsert(item.clone());
        store.save(&self.ledger).unwrap();
    }

    fn set_campaign(&self, campaign: Campaign) {
        CampaignStore {
            findings: vec![],
            initiatives: vec![],
            version: 1,
            campaigns: vec![campaign],
        }
        .save(&self.campaigns)
        .unwrap();
    }

    async fn run(&self, trigger: &Event) -> Vec<Event> {
        let block = self.block();
        assert!(block.accepts(trigger), "{:?} should be accepted", trigger.event_type);
        block.execute(trigger).await.unwrap().events
    }
}

fn lifecycle(event_type: EventType, item: &WorkItem) -> Event {
    Event::new(
        event_type,
        item.project.clone(),
        Throttle::Full,
        Event::serialize_payload(&WorkItemEventPayload::from_item(item)).unwrap(),
    )
    .with_trace_id(item.trace_id.clone())
}

fn terminal(reason: &str) -> CampaignTerminalPayload {
    CampaignTerminalPayload {
        campaign: CAMPAIGN.into(),
        project: PROJECT.into(),
        reason: reason.into(),
        cycles_completed: 12,
        cycles_landed: 3,
    }
}

fn completed(reason: &str) -> Event {
    Event::new(
        EventType::CampaignCompleted,
        PROJECT.into(),
        Throttle::Full,
        Event::serialize_payload(&terminal(reason)).unwrap(),
    )
}

fn cancelled(reason: &str, terminated_now: bool) -> Event {
    Event::new(
        EventType::CampaignCancelled,
        PROJECT.into(),
        Throttle::Full,
        Event::serialize_payload(&CampaignCancelledPayload {
            terminal: terminal(reason),
            terminated_now,
            discard_work: false,
            aborted_event_id: None,
            aborted_trace_id: None,
            operator_origin: None,
        })
        .unwrap(),
    )
}

/// `before`, settled `cancelled` with `reason` and nothing else changed.
fn assert_settled(after: &WorkItem, before: &WorkItem, reason: &str) {
    assert_eq!(after.state, WorkItemState::Cancelled, "{}", before.id);
    assert_eq!(after.reason, reason, "{}", before.id);
    assert!(after.settled_at.is_some());
    assert_eq!(after.disposition, before.disposition, "preservation evidence kept");
    assert_eq!(after.operator_action, None, "no person did this");
    let mut expected = before.clone();
    expected.state = after.state;
    expected.reason = after.reason.clone();
    expected.settled_at = after.settled_at;
    assert_eq!(after, &expected, "{}", before.id);
}

fn assert_announced(events: &[Event], settled: &[&WorkItem], ledger: &WorkItemStore) {
    assert_eq!(events.len(), settled.len());
    for (event, before) in events.iter().zip(settled) {
        let after = ledger.find(&before.id).unwrap();
        assert_eq!(event.event_type, EventType::WorkItemCancelled);
        assert_eq!(event.trace_id, before.trace_id, "on the cycle's own trace");
        assert_eq!(event.project, before.project);
        assert_eq!(
            event.parse_payload::<WorkItemEventPayload>().unwrap(),
            WorkItemEventPayload::from_item(after)
        );
    }
}

#[tokio::test]
async fn a_submitted_cycle_carries_every_earlier_open_cycle_of_its_campaign() {
    let carried = [
        cycle("wi_7", 7, WorkItemState::Preserved, 70),
        cycle("wi_9", 9, WorkItemState::NeedsDecision, 90),
        cycle("wi_10", 10, WorkItemState::Failed, 100),
        cycle("wi_11", 11, WorkItemState::Preserved, 110),
    ];
    let mut owner_cancelled = cycle("wi_8", 8, WorkItemState::Preserved, 80);
    // A failed formation run submitted before cycle 12 is carried with it.
    let mut formation = cycle("wi_formation", 11, WorkItemState::Failed, 115);
    formation.kind = WorkItemKind::Workflow;
    let mut carried = carried.to_vec();
    carried.push(formation);
    owner_cancelled.operator_action = Some(WorkItemOperatorAction {
        command: "close".into(),
        origin: "owner host".into(),
        previous_state: WorkItemState::Preserved,
        previous_reason: owner_cancelled.reason.clone(),
        previous_settled_at: owner_cancelled.settled_at,
    });
    let evidence = owner_cancelled.disposition.clone();
    owner_cancelled.settle_cancelled("owner closed", evidence, start());
    let landed = cycle("wi_6", 6, WorkItemState::Landed, 60);
    let untouched = [
        owner_cancelled,
        landed,
        item(
            "wi_other_campaign",
            Some(WorkSource::campaign("other", 2)),
            WorkItemState::Preserved,
            50,
        ),
        item(
            "wi_operator",
            Some(WorkSource::operator("laptop")),
            WorkItemState::Preserved,
            51,
        ),
        item("wi_sourceless", None, WorkItemState::NeedsDecision, 52),
    ];
    let submitted = cycle("wi_12", 12, WorkItemState::Queued, 120);
    let mut items = carried.clone();
    items.extend(untouched.iter().cloned());
    items.push(submitted.clone());
    let fixture = Fixture::new(&items, campaign(CampaignStatus::Active));

    let events = fixture.run(&lifecycle(EventType::WorkItemSubmitted, &submitted)).await;

    let ledger = fixture.ledger();
    for before in &carried {
        assert_settled(
            ledger.find(&before.id).unwrap(),
            before,
            "carried forward by campaign transient-recovery cycle 12 (wi_12)",
        );
    }
    for before in untouched.iter().chain([&submitted]) {
        assert_eq!(ledger.find(&before.id), Some(before), "{}", before.id);
    }
    assert_announced(&events, &carried.iter().collect::<Vec<_>>(), &ledger);
    // A repeated trigger settles nothing more.
    let bytes = foundry_sdk::files::read(&fixture.ledger).unwrap();
    let unexpected = fixture.run(&lifecycle(EventType::WorkItemStarted, &submitted)).await;
    assert!(
        unexpected.is_empty(),
        "expected `fixture.run(&lifecycle(EventType::WorkItemStarted, &submitted)).await` to be empty: {unexpected:?}"
    );
    assert_eq!(foundry_sdk::files::read(&fixture.ledger).unwrap(), bytes);
}

#[tokio::test]
async fn an_escalated_cycle_stays_open_until_the_campaign_advances_again() {
    let earlier = cycle("wi_3", 3, WorkItemState::Preserved, 30);
    let escalated = cycle("wi_4", 4, WorkItemState::NeedsDecision, 40);
    let fixture =
        Fixture::new(&[earlier.clone(), escalated.clone()], campaign(CampaignStatus::Escalated));

    // The escalated cycle settling carries its predecessor, not itself.
    let events = fixture.run(&lifecycle(EventType::WorkItemSettled, &escalated)).await;
    assert_eq!(events.len(), 1);
    assert_eq!(fixture.ledger().find(&escalated.id), Some(&escalated));

    // The owner decides; the campaign is live again and the question stands.
    fixture.set_campaign(campaign(CampaignStatus::Active));
    let unexpected = fixture.run(&lifecycle(EventType::WorkItemSettled, &escalated)).await;
    assert!(
        unexpected.is_empty(),
        "expected `fixture.run(&lifecycle(EventType::WorkItemSettled, &escalated)).await` to be empty: {unexpected:?}"
    );
    assert_eq!(fixture.ledger().find(&escalated.id), Some(&escalated));

    // The next advance submits cycle 5, which carries the escalated cycle.
    let next = cycle("wi_5", 5, WorkItemState::Queued, 50);
    fixture.write_item(&next);
    let events = fixture.run(&lifecycle(EventType::WorkItemSubmitted, &next)).await;
    let ledger = fixture.ledger();
    assert_settled(
        ledger.find(&escalated.id).unwrap(),
        &escalated,
        "carried forward by campaign transient-recovery cycle 5 (wi_5)",
    );
    assert_announced(&events, &[&escalated], &ledger);
}

/// A cycle the provider refused as unavailable is repeated under its own
/// number; the repeat carries the refused attempt, so the outage never waits
/// in the open list for a person.
#[tokio::test]
async fn a_repeated_cycle_number_carries_the_refused_attempt_but_not_itself() {
    let earlier = cycle("wi_3", 3, WorkItemState::Preserved, 30);
    let refused = cycle("wi_4_refused", 4, WorkItemState::Failed, 40);
    let repeat = cycle("wi_4_repeat", 4, WorkItemState::Queued, 45);
    let fixture = Fixture::new(
        &[earlier.clone(), refused.clone(), repeat.clone()],
        campaign(CampaignStatus::Active),
    );

    let events = fixture.run(&lifecycle(EventType::WorkItemStarted, &repeat)).await;

    let ledger = fixture.ledger();
    let reason = "carried forward by campaign transient-recovery cycle 4 (wi_4_repeat)";
    assert_settled(ledger.find(&refused.id).unwrap(), &refused, reason);
    assert_settled(ledger.find(&earlier.id).unwrap(), &earlier, reason);
    assert_eq!(ledger.find(&repeat.id), Some(&repeat), "the carrier never carries itself");
    assert_announced(&events, &[&earlier, &refused], &ledger);
}

#[tokio::test]
async fn completion_settles_every_remaining_open_cycle_with_its_reason() {
    let open = [
        cycle("wi_1", 1, WorkItemState::Failed, 10),
        cycle("wi_2", 2, WorkItemState::Preserved, 20),
    ];
    let mut done = campaign(CampaignStatus::Active);
    assert_eq!(done.complete("done evidence met", start(), &[]).unwrap(), Transition::Applied);
    let fixture = Fixture::new(&open, done);

    let events = fixture.run(&completed("done evidence met")).await;

    let ledger = fixture.ledger();
    assert_settled(
        ledger.find("wi_1").unwrap(),
        &open[0],
        "carried forward by campaign transient-recovery cycle 2 (wi_2)",
    );
    assert_settled(
        ledger.find("wi_2").unwrap(),
        &open[1],
        "campaign transient-recovery completed: done evidence met",
    );
    assert_announced(&events, &[&open[0], &open[1]], &ledger);
}

#[tokio::test]
async fn a_graceful_cancel_settles_the_in_flight_cycle_when_it_finishes() {
    let open = cycle("wi_1", 1, WorkItemState::NeedsDecision, 10);
    let in_flight = cycle("wi_2", 2, WorkItemState::Running, 20);
    let fixture =
        Fixture::new(&[open.clone(), in_flight.clone()], campaign(CampaignStatus::Active));
    let mut stopped = campaign(CampaignStatus::Active);
    assert_eq!(stopped.cancel("owner stopped", start()).unwrap(), Transition::Applied);
    fixture.set_campaign(stopped);

    // The cancellation carries the open cycle; the running one is left to finish.
    let events = fixture.run(&cancelled("owner stopped", false)).await;
    assert_eq!(events.len(), 1);
    assert_eq!(fixture.ledger().find(&in_flight.id), Some(&in_flight));

    // It finishes after CampaignCancelled, preserved, and is not stranded.
    let mut finished = in_flight.clone();
    finished.state = WorkItemState::Preserved;
    finished.reason = "remainder".into();
    finished.disposition = cycle("wi_2", 2, WorkItemState::Preserved, 20).disposition;
    fixture.write_item(&finished);
    let events = fixture.run(&lifecycle(EventType::WorkItemSettled, &finished)).await;

    let ledger = fixture.ledger();
    assert_settled(
        ledger.find(&finished.id).unwrap(),
        &finished,
        "campaign transient-recovery cancelled: owner stopped",
    );
    assert_announced(&events, &[&finished], &ledger);
}

/// `campaign cancel --now` without `--discard-work` keeps the aborted cycle
/// for its owner. Neither the campaign's terminal event nor the kept cycle's
/// own settlement may close it, whichever reaches this block first.
#[tokio::test]
async fn a_cycle_kept_by_cancel_now_stays_open_through_the_terminal_sweep() {
    let earlier = cycle("wi_1", 1, WorkItemState::Preserved, 10);
    let mut kept = cycle("wi_2", 2, WorkItemState::Running, 20);
    kept.settle_kept_by_campaign_cancel(
        WorkItemState::Preserved,
        "campaign transient-recovery cancelled: wrong approach",
        cycle("wi_2", 2, WorkItemState::Preserved, 20).disposition,
        "max-headroom".into(),
        start(),
    );
    let mut stopped = campaign(CampaignStatus::Active);
    assert_eq!(stopped.cancel("wrong approach", start()).unwrap(), Transition::Applied);
    let fixture = Fixture::new(&[earlier.clone(), kept.clone()], stopped);

    let events = fixture.run(&cancelled("wrong approach", true)).await;
    let ledger = fixture.ledger();
    assert_settled(
        ledger.find(&earlier.id).unwrap(),
        &earlier,
        "carried forward by campaign transient-recovery cycle 2 (wi_2)",
    );
    assert_announced(&events, &[&earlier], &ledger);
    assert_eq!(ledger.find(&kept.id), Some(&kept));

    let events = fixture.run(&lifecycle(EventType::WorkItemSettled, &kept)).await;
    assert!(events.is_empty(), "{events:?}");
    assert_eq!(fixture.ledger().find(&kept.id), Some(&kept));
}

#[tokio::test]
async fn an_owner_cancelled_carrier_carries_nothing() {
    let open = cycle("wi_1", 1, WorkItemState::Preserved, 10);
    let mut stopped_cycle = cycle("wi_2", 2, WorkItemState::Queued, 20);
    stopped_cycle.settle_cancelled("cancelled by operator", None, start());
    let fixture =
        Fixture::new(&[open.clone(), stopped_cycle.clone()], campaign(CampaignStatus::Active));

    let unexpected = fixture.run(&lifecycle(EventType::WorkItemSettled, &open)).await;
    assert!(
        unexpected.is_empty(),
        "expected `fixture.run(&lifecycle(EventType::WorkItemSettled, &open)).await` to be empty: {unexpected:?}"
    );

    assert_eq!(fixture.ledger().find(&open.id), Some(&open));
}

#[test]
fn a_concurrent_owner_action_wins_because_the_decision_is_taken_under_the_gate() {
    // The decision reads the ledger it writes, under the write gate. An owner
    // close that lands before the gate is taken is what the sweep sees.
    let mut closed = cycle("wi_1", 1, WorkItemState::Preserved, 10);
    let next = cycle("wi_2", 2, WorkItemState::Queued, 20);
    let mut store = WorkItemStore {
        version: 1,
        items: vec![closed.clone(), next],
    };
    let evidence = closed.disposition.clone();
    closed.settle_cancelled("owner closed", evidence, start());
    store.upsert(closed.clone());

    let settled = super::settle_campaign_cycles(&mut store, CAMPAIGN, PROJECT, Some("x"), start());

    assert!(settled.is_empty(), "expected `settled` to be empty: {settled:?}");
    assert_eq!(store.find("wi_1"), Some(&closed));
}

#[test]
fn only_campaign_cycle_and_formation_lifecycle_and_terminal_events_are_accepted() {
    let fixture = Fixture::new(&[], campaign(CampaignStatus::Active));
    let block = fixture.block();
    let operator = item("wi_op", Some(WorkSource::operator("laptop")), WorkItemState::Queued, 1);
    let sourceless = item("wi_none", None, WorkItemState::Queued, 1);
    let cycle_item = cycle("wi_c", 1, WorkItemState::Queued, 1);
    assert!(!block.accepts(&lifecycle(EventType::WorkItemSubmitted, &operator)));
    assert!(!block.accepts(&lifecycle(EventType::WorkItemSubmitted, &sourceless)));
    assert!(!block.accepts(&lifecycle(EventType::WorkItemCancelled, &cycle_item)));
    assert!(block.accepts(&lifecycle(EventType::WorkItemSubmitted, &cycle_item)));
    let mut formation = cycle_item.clone();
    formation.kind = WorkItemKind::Workflow;
    assert!(block.accepts(&lifecycle(EventType::WorkItemSettled, &formation)));
    let mut unrelated_workflow = operator.clone();
    unrelated_workflow.kind = WorkItemKind::Workflow;
    assert!(!block.accepts(&lifecycle(EventType::WorkItemSettled, &unrelated_workflow)));
    assert!(block.accepts(&completed("")));
    assert!(block.accepts(&cancelled("why", true)));
    assert_eq!(
        sweep_for(&completed("")).unwrap().terminal.as_deref(),
        Some("campaign transient-recovery completed")
    );
}

#[test]
fn a_dry_run_reads_and_writes_nothing() {
    let fixture = Fixture::new(&[], campaign(CampaignStatus::Active));
    let path: &Path = &fixture.ledger;
    let before = foundry_sdk::files::read(path).unwrap();
    let cycle_item = cycle("wi_c", 1, WorkItemState::Queued, 1);
    assert!(
        fixture
            .block()
            .dry_run_events(&lifecycle(EventType::WorkItemSubmitted, &cycle_item))
            .is_empty(),
        "a dry run announces nothing"
    );
    assert_eq!(foundry_sdk::files::read(path).unwrap(), before);
}

fn formation(id: &str, state: WorkItemState, minutes: i64) -> WorkItem {
    let mut item = item(id, Some(WorkSource::campaign(CAMPAIGN, 0)), state, minutes);
    item.kind = WorkItemKind::Workflow;
    item
}

#[tokio::test]
async fn a_formation_run_is_carried_only_by_a_cycle_submitted_after_it() {
    let before = formation("wi_formation_before", WorkItemState::Failed, 10);
    let carrier = cycle("wi_cycle_2", 2, WorkItemState::Running, 20);
    let after = formation("wi_formation_after", WorkItemState::Failed, 30);
    let fixture = Fixture::new(
        &[before.clone(), carrier.clone(), after.clone()],
        campaign(CampaignStatus::Active),
    );

    let events = fixture.run(&lifecycle(EventType::WorkItemStarted, &carrier)).await;

    let ledger = fixture.ledger();
    assert_settled(
        ledger.find(&before.id).unwrap(),
        &before,
        "carried forward by campaign transient-recovery cycle 2 (wi_cycle_2)",
    );
    assert_announced(&events, &[&before], &ledger);
    // A formation run never carries: the later one is not a cycle and stays
    // open, and so does the running cycle.
    assert_eq!(ledger.find(&after.id), Some(&after));
    assert_eq!(ledger.find(&carrier.id), Some(&carrier));
}

#[tokio::test]
async fn a_terminal_campaign_settles_its_open_formation_runs() {
    let failed = formation("wi_formation", WorkItemState::Failed, 10);
    let fixture = Fixture::new(std::slice::from_ref(&failed), campaign(CampaignStatus::Active));
    let mut stopped = campaign(CampaignStatus::Active);
    assert_eq!(stopped.cancel("owner stopped", start()).unwrap(), Transition::Applied);
    fixture.set_campaign(stopped);

    // A formation run that settles failed after the cancellation finds the
    // campaign terminal, exactly as an in-flight cycle does.
    let events = fixture.run(&lifecycle(EventType::WorkItemSettled, &failed)).await;
    let ledger = fixture.ledger();
    assert_settled(
        ledger.find(&failed.id).unwrap(),
        &failed,
        "campaign transient-recovery cancelled: owner stopped",
    );
    assert_announced(&events, &[&failed], &ledger);

    let leftover = formation("wi_formation_2", WorkItemState::Failed, 20);
    fixture.write_item(&leftover);
    let events = fixture.run(&completed("done evidence met")).await;
    let ledger = fixture.ledger();
    assert_settled(
        ledger.find(&leftover.id).unwrap(),
        &leftover,
        "campaign transient-recovery completed: done evidence met",
    );
    assert_announced(&events, &[&leftover], &ledger);
}

#[tokio::test]
async fn initiative_source_keeps_member_cycles_separate_when_carried_forward() {
    let mut old = cycle("old-member", 1, WorkItemState::Preserved, 1);
    let mut next = cycle("new-member", 2, WorkItemState::Running, 2);
    let mut other = cycle("other-member", 1, WorkItemState::Preserved, 1);
    for (item, member, number) in [
        (&mut old, CAMPAIGN, 1),
        (&mut next, CAMPAIGN, 2),
        (&mut other, "other-campaign", 1),
    ] {
        item.source = Some(WorkSource::initiative("shared", number));
        item.started_root = Some(Event::new(
            EventType::ExecutionRequested,
            PROJECT.into(),
            Throttle::Full,
            serde_json::json!({"workflow":"task","campaign":member,"campaign_cycle":number}),
        ));
    }
    let fixture = Fixture::new(&[old, next.clone(), other], campaign(CampaignStatus::Active));
    let event = super::super::event_from_infallible_payload(
        EventType::WorkItemStarted,
        PROJECT,
        Throttle::Full,
        &WorkItemEventPayload::from_item(&next),
    );
    let events = fixture.run(&event).await;
    assert_eq!(events.len(), 1);
    assert_eq!(fixture.ledger().find("old-member").unwrap().state, WorkItemState::Cancelled);
    assert_eq!(fixture.ledger().find("other-member").unwrap().state, WorkItemState::Preserved);
}
