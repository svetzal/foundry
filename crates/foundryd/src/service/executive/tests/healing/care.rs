//! Every stopped item has exactly one holder, and the holder's word is true.
use super::super::super::{
    care::{Care, Holder, Watch},
    heal::{Survey, match_records},
    maintenance::RunFailure,
    obligations::Facts,
    policy::ExecutivePolicy,
};
use super::*;
use crate::proto::{
    GetWorkItemRequest, ListWorkItemsRequest, WorkItemCare, foundry_server::Foundry,
};
use foundry_sdk::{registry::Registry, sentinel::SentinelStore};
use std::collections::{BTreeMap, BTreeSet};

const UNSEEN: &str = "Foundry has not looked at this yet.";

fn root(kind: EventType, project: &str, payload: serde_json::Value) -> Event {
    Event::new(kind, project.into(), Throttle::Full, payload)
}

/// A finished run of `kind`, not a task.
fn run(id: &str, kind: EventType, project: &str, state: WorkItemState, second: i64) -> WorkItem {
    let mut run = ledger_item(id, project, state, second, Some(second), Some(second + 1));
    run.kind = match kind {
        EventType::ReleaseRequested => WorkItemKind::Release,
        EventType::VulnerabilityDetected => WorkItemKind::Remediation,
        EventType::ProjectRunStarted => WorkItemKind::Maintenance,
        _ => WorkItemKind::Workflow,
    };
    run.started_root = Some(root(kind, project, json!({"project":project})));
    run.execution_completed = true;
    run
}

fn failed(id: &str, kind: EventType, project: &str, second: i64) -> WorkItem {
    run(id, kind, project, WorkItemState::Failed, second)
}

pub(super) fn advance_of(campaign: &str, id: &str, second: i64) -> WorkItem {
    let mut advance = failed(id, EventType::CampaignAdvanceRequested, "sample", second);
    advance.started_root = Some(root(
        EventType::CampaignAdvanceRequested,
        "sample",
        json!({"campaign":campaign,"project":"sample"}),
    ));
    advance
}

/// Every advance the executive started, oldest first.
pub(super) fn advances(service: &FoundryService) -> Vec<WorkItem> {
    let of_executive = |item: &WorkItem| {
        let root = item.started_root.as_ref().or(item.pending_root.as_ref());
        root.is_some_and(|root| root.payload_str("operator_origin") == Some(EXECUTIVE_AUTHORITY))
    };
    ledger(service).items.into_iter().filter(of_executive).collect()
}

/// Run `id` and fail it, so long ago that its campaign is not about to move.
pub(super) fn fail_long_ago(service: &FoundryService, id: &str, reason: &str) {
    let mut store = ledger(service);
    let item = store.find_mut(id).unwrap();
    item.started_root = item.pending_root.take();
    item.started_at = Some(at(2));
    item.execution_completed = true;
    item.settle_failed(reason, at(3));
    store.save(&service.work_items_path).unwrap();
}

pub(super) struct World {
    pub(super) items: Vec<WorkItem>,
    pub(super) campaigns: Vec<Campaign>,
    registry: Registry,
    sentinels: SentinelStore,
    pub(super) policy: ExecutivePolicy,
    runs: BTreeMap<String, RunFailure>,
}

impl World {
    pub(super) fn new(items: Vec<WorkItem>) -> Self {
        let home = foundry_sdk::test_support::MemoryDir::new();
        let registry = open(home.path()).ctx.registry.read().unwrap().clone();
        Self {
            items,
            campaigns: vec![],
            registry,
            sentinels: SentinelStore::default_seed(),
            policy: ExecutivePolicy::default(),
            runs: BTreeMap::new(),
        }
    }

    pub(super) fn registry_skip(&mut self, why: Option<&str>) {
        self.registry.projects[0].skip = why.map(str::to_owned);
    }

    pub(super) fn survey(&self) -> Survey {
        let ledger = WorkItemStore {
            version: WORK_ITEM_STORE_VERSION,
            items: self.items.clone(),
        };
        let campaigns = CampaignStore {
            campaigns: self.campaigns.clone(),
            ..CampaignStore::default()
        };
        let sensed = Facts {
            ledger: &ledger,
            campaigns: &campaigns,
            registry: &self.registry,
            sentinels: &self.sentinels,
            policy: &self.policy,
            runs: &self.runs,
            tracked: &[],
            now: at(1_000_000),
        }
        .sense();
        Survey {
            ledger,
            campaigns,
            sensed,
        }
    }

    /// Who holds each stopped item after one pass over this world.
    fn cares(&self) -> BTreeMap<String, Care> {
        let survey = self.survey();
        let mut records = Vec::new();
        let (dealt, _) = match_records(&mut records, &survey);
        let mut watch = Watch::default();
        watch.publish(&survey, &self.policy, &dealt, &records);
        self.items
            .iter()
            .filter_map(|item| Some((item.id.clone(), watch.care(item)?)))
            .collect()
    }

    pub(super) fn care(&self, id: &str) -> Care {
        self.cares().remove(id).unwrap()
    }
}

pub(super) fn holder(world: &World, id: &str) -> Holder {
    world.care(id).holder
}

/// Every kind of item in every stopped state, as plainly as the ledger can
/// hold one.
#[test]
fn each_kind_and_state_has_the_holder_the_guide_names() {
    use WorkItemKind as K;
    use WorkItemState::{Failed, NeedsDecision, Preserved};
    let kinds = [
        // (kind, preserved, needs_decision, failed), as the executive opens it
        (K::Task, Holder::Foundry, Holder::Foundry, Holder::Foundry),
        (K::FollowUp, Holder::Foundry, Holder::Foundry, Holder::Foundry),
        (K::CampaignCycle, Holder::Foundry, Holder::Foundry, Holder::Foundry),
        (K::MajorUpgrade, Holder::Foundry, Holder::Foundry, Holder::Foundry),
        (K::Maintenance, Holder::Foundry, Holder::Foundry, Holder::Foundry),
        (K::Release, Holder::Foundry, Holder::Foundry, Holder::Foundry),
        (K::Remediation, Holder::Foundry, Holder::Foundry, Holder::Foundry),
        (K::Workflow, Holder::Foundry, Holder::Foundry, Holder::Foundry),
    ];
    for (kind, preserved, undecided, broken) in kinds {
        for (state, expected) in [
            (Preserved, preserved),
            (NeedsDecision, undecided),
            (Failed, broken),
        ] {
            let mut stopped = item("wi_one", state, 1);
            stopped.kind = kind;
            let mut world = World::new(vec![stopped]);
            let care = world.care("wi_one");
            assert_eq!(care.holder, expected, "{kind:?} {state:?}: {care:?}");
            assert_ne!(care.next_step, UNSEEN, "{kind:?} {state:?}");

            world.policy.self_heal = false;
            let care = world.care("wi_one");
            let scheduled = kind == K::Maintenance;
            let expected = if scheduled {
                Holder::Foundry
            } else {
                Holder::Owner
            };
            assert_eq!(care.holder, expected, "self_heal off, {kind:?} {state:?}: {care:?}");
            if !scheduled {
                assert!(care.next_step.contains("self_heal is off"), "{care:?}");
                assert!(care.next_step.contains("foundry queue close wi_one"), "{care:?}");
            }
        }
    }
}

/// Walk every combination of what the ledger, the campaigns, the registry, the
/// policy and the schedule can say about one stopped item.
#[test]
#[allow(
    clippy::too_many_lines,
    reason = "one flat product of the possible worlds"
)]
fn no_stopped_item_is_ever_without_a_holder() {
    let kinds = [
        WorkItemKind::Task,
        WorkItemKind::FollowUp,
        WorkItemKind::CampaignCycle,
        WorkItemKind::MajorUpgrade,
        WorkItemKind::Maintenance,
        WorkItemKind::Release,
        WorkItemKind::Remediation,
        WorkItemKind::Workflow,
    ];
    let roots = [
        None,
        Some(EventType::ExecutionRequested),
        Some(EventType::ValidationRequested),
        Some(EventType::CampaignAdvanceRequested),
        Some(EventType::InitiativeAdvanceRequested),
        Some(EventType::MaintenanceSummaryRequested),
        Some(EventType::OpsDigestStarted),
        Some(EventType::ReleaseRequested),
        Some(EventType::GreetingRequested),
    ];
    let campaigns = [
        None,
        Some(CampaignStatus::Staged),
        Some(CampaignStatus::Active),
        Some(CampaignStatus::Paused),
        Some(CampaignStatus::Escalated),
        Some(CampaignStatus::Completed),
    ];
    let policies = [
        ExecutivePolicy::default(),
        ExecutivePolicy {
            self_heal: false,
            ..Default::default()
        },
        ExecutivePolicy {
            self_heal_excluded_projects: vec!["sample".into(), "system".into()],
            ..Default::default()
        },
        ExecutivePolicy {
            max_active_repairs: 0,
            ..Default::default()
        },
        ExecutivePolicy::unreadable(),
    ];
    let failures = [
        None,
        Some(RunFailure::NoGate),
        Some(RunFailure::AfterMaintenance(vec![])),
        Some(RunFailure::WithoutMaintenance(vec![])),
    ];
    let mut worlds = 0;
    for (project, skipped) in [
        ("sample", false),
        ("sample", true),
        ("system", false),
        ("elsewhere", false),
    ] {
        for scheduled in [true, false] {
            for policy in &policies {
                let mut world = World::new(vec![]);
                world.policy = policy.clone();
                world.registry.projects[0].skip = skipped.then(|| "on hold".into());
                for sentinel in &mut world.sentinels.sentinels {
                    sentinel.enabled = scheduled;
                }
                for kind in kinds {
                    for event in &roots {
                        for status in campaigns {
                            for state in [
                                WorkItemState::Preserved,
                                WorkItemState::NeedsDecision,
                                WorkItemState::Failed,
                            ] {
                                let mut stopped =
                                    ledger_item("wi_one", project, state, 1, None, Some(2));
                                stopped.kind = kind;
                                if status.is_some() {
                                    stopped.source = Some(WorkSource::campaign("c", 1));
                                }
                                let payload = json!({"campaign":"c","initiative":"gone"});
                                stopped.started_root =
                                    event.clone().map(|kind| root(kind, project, payload));
                                world.campaigns = status
                                    .map(|status| campaign("c", status))
                                    .into_iter()
                                    .collect();
                                let failure = &failures[worlds % failures.len()];
                                world.runs = failure
                                    .iter()
                                    .map(|failure| ("wi_one".to_owned(), failure.clone()))
                                    .collect();
                                world.items = vec![stopped];
                                assert_held(&world);
                                worlds += 1;
                            }
                        }
                    }
                }
            }
        }
    }
    assert!(worlds > 50_000, "{worlds}");
}

fn assert_held(world: &World) {
    let one = &world.items[0];
    let survey = world.survey();
    let sensed = &survey.sensed;
    let places = [
        sensed.obligations.iter().filter(|owed| owed.items.contains(&one.id)).count(),
        usize::from(sensed.leftovers.contains_key(&one.id)),
        usize::from(sensed.held.contains_key(&one.id)),
        usize::from(sensed.behind.contains_key(&one.id)),
    ];
    let shown = || format!("{one:?} {:?}", world.campaigns.first().map(|c| c.status));
    assert_eq!(places.iter().sum::<usize>(), 1, "{places:?} {}", shown());
    let mut records = Vec::new();
    let (dealt, _) = match_records(&mut records, &survey);
    let mut watch = Watch::default();
    watch.publish(&survey, &world.policy, &dealt, &records);
    let care = watch.care(one).unwrap();
    assert_ne!(care.next_step, UNSEEN, "{}", shown());
    assert!(care.next_step.ends_with(['.', '?']), "{care:?} {}", shown());
}

#[test]
fn work_waiting_for_other_stopped_work_is_held_by_whoever_holds_that() {
    let blocked = |id: &str, on: &str, second| {
        let mut waiting = item(id, WorkItemState::NeedsDecision, second);
        waiting.depends_on = vec![on.into()];
        waiting.pending_root = Some(root(EventType::ExecutionRequested, "sample", json!({})));
        waiting
    };
    let world = World::new(vec![
        failed("wi_iterate", EventType::ReleaseRequested, "elsewhere", 1),
        blocked("wi_second", "wi_iterate", 2),
        blocked("wi_third", "wi_second", 3),
        blocked("wi_orphan", "wi_gone", 4),
        blocked("wi_a", "wi_b", 5),
        blocked("wi_b", "wi_a", 6),
    ]);
    let cares = world.cares();
    for id in ["wi_iterate", "wi_second", "wi_third", "wi_a", "wi_b"] {
        assert_eq!(cares[id].holder, Holder::Owner, "{id}: {:?}", cares[id]);
    }
    assert!(cares["wi_third"].next_step.contains("not a registered project"));
    assert!(cares["wi_a"].next_step.contains("foundry queue release wi_a"));
    let orphan = &cares["wi_orphan"];
    assert!(orphan.investigation_id.is_some(), "Foundry asks about it: {orphan:?}");
}

#[test]
fn a_kept_cycle_and_a_campaigns_own_stops_say_who_moves_next() {
    let mut kept = item("wi_kept", WorkItemState::Preserved, 1);
    kept.settle_kept_by_campaign_cancel(
        WorkItemState::Preserved,
        "kept",
        None,
        "owner".into(),
        at(2),
    );
    let mut world = World::new(vec![kept, advance_of("ship", "wi_advance", 3)]);
    assert_eq!(holder(&world, "wi_kept"), Holder::Kept);

    world.campaigns = vec![campaign("ship", CampaignStatus::Paused)];
    let care = world.care("wi_advance");
    assert_eq!(care.holder, Holder::Owner);
    assert!(care.next_step.contains("foundry campaign resume ship"), "{care:?}");

    world.campaigns = vec![escalated("ship")];
    let care = world.care("wi_advance");
    assert!(care.investigation_id.is_some(), "the escalation's record covers it: {care:?}");
}

#[test]
fn a_scheduled_run_is_named_only_while_it_is_scheduled() {
    let mut world = World::new(vec![
        failed("wi_digest", EventType::OpsDigestStarted, "system", 1),
        failed("wi_validation", EventType::ValidationRequested, "sample", 2),
        failed("wi_nightly", EventType::ProjectRunStarted, "sample", 3),
    ]);
    world.runs.insert("wi_nightly".into(), RunFailure::NoGate);
    let cares = world.cares();
    assert!(cares["wi_digest"].next_step.contains("next scheduled ops-digest run"));
    assert!(
        cares["wi_validation"]
            .next_step
            .contains("next nightly run checks sample again")
    );
    assert!(cares["wi_nightly"].next_step.contains("next nightly run tries again"));
    assert!(cares.values().all(|care| care.investigation_id.is_none()), "{cares:?}");

    for sentinel in &mut world.sentinels.sentinels {
        sentinel.enabled = false;
    }
    let cares = world.cares();
    assert!(cares["wi_nightly"].investigation_id.is_some(), "{cares:?}");
    for id in ["wi_digest", "wi_validation"] {
        assert!(cares[id].next_step.contains("It only reads"), "{cares:?}");
    }
}

/// `count` runs of `kind` that failed, numbered from the first.
fn failures(kind: &EventType, project: &str, count: i64) -> Vec<WorkItem> {
    (1..=count)
        .map(|n| failed(&format!("wi_{n}"), kind.clone(), project, n * 10))
        .collect()
}

/// Close `item` as `origin` did, after it failed.
fn closed_by(mut item: WorkItem, origin: &str) -> WorkItem {
    item.operator_action = Some(foundry_sdk::work_item::WorkItemOperatorAction {
        command: "close".into(),
        origin: origin.into(),
        previous_state: item.state,
        previous_reason: item.reason.clone(),
        previous_settled_at: item.settled_at,
    });
    item.settle_cancelled("closed", None, at(999));
    item
}

#[test]
fn a_schedule_that_fails_three_times_in_a_row_becomes_one_question() {
    for (kind, project) in [
        (EventType::OpsDigestStarted, "system"),
        (EventType::SupplyChainScanStarted, "system"),
        (EventType::MaintenanceSummaryRequested, "system"),
        (EventType::ValidationRequested, "sample"),
    ] {
        let two = World::new(failures(&kind, project, 2)).cares();
        for care in two.values() {
            assert!(care.next_step.contains("After 3 failures in a row"), "{kind}: {care:?}");
            assert_eq!(care.investigation_id, None, "{kind}");
        }
        let three = World::new(failures(&kind, project, 3)).cares();
        let asked: BTreeSet<_> = three.values().map(|care| &care.investigation_id).collect();
        assert_eq!((three.len(), asked.len()), (3, 1), "{kind}: one question for all three");
        assert!(three["wi_1"].investigation_id.is_some(), "{kind}: {three:?}");
    }
}

#[test]
fn failures_in_a_row_are_counted_from_the_last_good_run_or_the_owners_last_close() {
    let kind = EventType::OpsDigestStarted;
    let asked = |change: &dyn Fn(&mut Vec<WorkItem>)| {
        let mut items = failures(&kind, "system", 3);
        change(&mut items);
        World::new(items).care("wi_3").investigation_id.is_some()
    };
    assert!(asked(&|_| ()));
    let close = |items: &mut Vec<WorkItem>, at: usize, origin: &str| {
        items[at] = closed_by(items[at].clone(), origin);
    };
    assert!(
        asked(&|items| close(items, 0, EXECUTIVE_AUTHORITY)),
        "Foundry's own closes count"
    );
    assert!(!asked(&|items| close(items, 0, "desk")), "the owner has dealt with that one");
    assert!(!asked(&|items| {
        items[1] = run("wi_2", kind.clone(), "system", WorkItemState::Landed, 20);
    }));
    assert!(!asked(&|items| items[0].project = "sample".into()), "another project's run");
    assert!(!asked(&|items| {
        items[0].started_root.as_mut().unwrap().throttle = Throttle::DryRun;
    }));
    // Three new failures after the owner closed three.
    let mut items: Vec<_> = failures(&kind, "system", 6);
    for item in &mut items[..3] {
        *item = closed_by(item.clone(), super::super::super::heal::OWNER_ANSWER);
    }
    let fifth = World::new(items[..5].to_vec()).care("wi_5");
    assert!(fifth.investigation_id.is_none(), "{fifth:?}");
    assert!(World::new(items).care("wi_6").investigation_id.is_some());
}

#[test]
fn a_good_nightly_counts_as_a_good_run_of_a_validation() {
    let mut items = failures(&EventType::ValidationRequested, "sample", 3);
    items.push(run(
        "wi_night",
        EventType::ProjectRunStarted,
        "sample",
        WorkItemState::Landed,
        15,
    ));
    let care = World::new(items).care("wi_3");
    assert!(care.next_step.contains("next nightly run checks sample again"), "{care:?}");
}

#[test]
fn three_good_nights_without_a_clean_audit_reach_the_owner() {
    let mut vulnerable = failed("wi_open", EventType::ProjectRunStarted, "sample", 1);
    vulnerable.unresolved_advisory = Some("GHSA-1".into());
    let mut world = World::new(vec![vulnerable]);
    world.registry.projects[0].actions.audit = true;
    for night in 1..=3 {
        world.items.push(run(
            &format!("wi_night{night}"),
            EventType::ProjectRunStarted,
            "sample",
            WorkItemState::Landed,
            night * 10,
        ));
        let care = world.care("wi_open");
        assert_eq!(care.investigation_id.is_some(), night == 3, "night {night}: {care:?}");
    }
    // A failed night that a later one settled passed nothing.
    world.items[1].settle_landed("superseded by maintenance wi_night2, which completed", at(21));
    let care = world.care("wi_open");
    assert!(care.next_step.contains("without a clean security audit"), "{care:?}");
}

#[test]
fn nights_that_never_maintain_the_project_are_not_waited_for_forever() {
    let red = || {
        RunFailure::WithoutMaintenance(vec![super::super::super::maintenance::GateFailure {
            command: "cargo test".into(),
            output: "red".into(),
        }])
    };
    let mut world = World::new(failures(&EventType::ProjectRunStarted, "sample", 2));
    world.registry.projects[0].actions.maintain = true;
    for run in ["wi_1", "wi_2", "wi_3"] {
        world.runs.insert(run.into(), red());
    }
    assert!(world.care("wi_2").next_step.contains("maintains sample first"));
    world.items = failures(&EventType::ProjectRunStarted, "sample", 3);
    let sensed = world.survey().sensed;
    assert_eq!(sensed.obligations.len(), 1);
    assert!(matches!(
        sensed.obligations[0].need,
        super::super::super::obligations::Need::Gates { .. }
    ));
    world.policy.self_heal = false;
    assert_eq!(holder(&world, "wi_3"), Holder::Owner, "and not promised where it may not act");
}

#[test]
fn a_failed_run_that_only_reads_owes_nothing_unless_a_schedule_repeats_it() {
    let closes = |item: WorkItem| {
        let mut world = World::new(vec![item]);
        world.sentinels.sentinels.clear();
        let care = world.care("wi_1");
        assert_eq!(care.next_step.contains("It only reads"), care.investigation_id.is_none());
        care.investigation_id.is_none()
    };
    for kind in [
        EventType::DriftAssessmentRequested,
        EventType::DependencyReviewRequested,
        EventType::CommitDigestStarted,
        EventType::OpsDigestStarted,
        EventType::ValidationRequested,
        EventType::GreetingRequested,
        EventType::SupplyChainScanStarted,
    ] {
        assert!(closes(failed("wi_1", kind.clone(), "sample", 1)), "{kind}");
    }
    for kind in [
        EventType::ReleaseRequested,
        EventType::VulnerabilityDetected,
        EventType::ProjectIterationRequested,
        EventType::PipelineCheckRequested,
        EventType::ScanRequested,
        // It also starts the major upgrades.
        EventType::MaintenanceSummaryRequested,
        EventType::Custom("something_new".into()),
    ] {
        assert!(!closes(failed("wi_1", kind.clone(), "sample", 1)), "{kind}");
    }
    let mut repairing = failed("wi_1", EventType::SupplyChainScanStarted, "sample", 1);
    repairing.reserved_projects = vec!["sample".into()];
    assert!(!closes(repairing), "a scan that may fix what it finds");
}

#[test]
fn a_failed_read_stays_for_ten_minutes_and_then_closes_with_the_reason() {
    let mut item = failed("wi_1", EventType::DriftAssessmentRequested, "sample", 1);
    item.settled_at = Some(at(1_000_000 - 599));
    let mut world = World::new(vec![item]);
    assert!(world.survey().sensed.leftovers.is_empty());
    assert!(world.care("wi_1").next_step.contains("Foundry closes it soon"));
    world.policy.self_heal = false;
    assert_eq!(holder(&world, "wi_1"), Holder::Owner, "nobody closes it then");
    world.policy.self_heal = true;
    world.items[0].settled_at = Some(at(1_000_000 - 600));
    let closed = super::super::super::obligations::Moot::Closed(
        "It only reads, so its failure left nothing to repair. Run it again when you need it."
            .into(),
    );
    assert_eq!(world.survey().sensed.leftovers.get("wi_1"), Some(&closed));
}

#[tokio::test(start_paused = true)]
async fn closing_the_question_of_a_failing_schedule_asks_again_only_after_three_more() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    *service.sentinels.write().unwrap() = SentinelStore::default_seed();
    let mut digests = failures(&EventType::OpsDigestStarted, "system", 6).into_iter();
    write_ledger(&service.work_items_path, digests.by_ref().take(3).collect());
    pass(&service).await;
    let asked = only(&service).await;
    assert_eq!(asked.state, "needs_attention");
    answer(&service, &asked, "close", "").await.unwrap();
    pass(&service).await;
    for (n, digest) in digests.enumerate() {
        assert_eq!(only(&service).await.state, "completed", "after {n} more");
        let mut store = ledger(&service);
        store.items.push(digest);
        store.save(&service.work_items_path).unwrap();
        pass(&service).await;
    }
    let again = only(&service).await;
    assert_eq!(again.state, "needs_attention", "the same record asks again");
}

#[test]
fn a_major_upgrade_waits_for_the_nightly_until_the_nightly_passes_it_by() {
    let mut upgrade = item("wi_major", WorkItemState::Preserved, 1);
    upgrade.kind = WorkItemKind::MajorUpgrade;
    upgrade.objective = "Upgrade dep from 1 to 2 in sample: do it.".into();
    let mut world = World::new(vec![upgrade.clone()]);
    world.registry.projects[0].update_policy = Some(foundry_sdk::registry::UpdatePolicy::Major);
    assert!(world.care("wi_major").next_step.contains("majors lane"));
    for night in 1..=3 {
        world.items.push(run(
            &format!("wi_night{night}"),
            EventType::ProjectRunStarted,
            "sample",
            WorkItemState::Landed,
            night * 10,
        ));
    }
    assert!(world.care("wi_major").investigation_id.is_some(), "now it is asked about");
    let mut done = upgrade;
    done.id = "wi_done".into();
    done.state = WorkItemState::Landed;
    done.submitted_at = at(50);
    world.items.push(done);
    assert!(world.care("wi_major").next_step.contains("A later task landed this upgrade"));
}

async fn listed(service: &FoundryService, id: &str) -> Option<WorkItemCare> {
    let request = ListWorkItemsRequest::default();
    let items = service
        .list_work_items(tonic::Request::new(request))
        .await
        .unwrap()
        .into_inner()
        .items;
    let one = service
        .get_work_item(tonic::Request::new(GetWorkItemRequest { id: id.into() }))
        .await
        .unwrap()
        .into_inner()
        .item
        .unwrap();
    let listed = items.into_iter().find(|item| item.id == id).unwrap();
    assert_eq!(listed.care, one.care, "both reads agree");
    one.care
}

#[tokio::test(start_paused = true)]
async fn reads_say_who_holds_an_item_and_never_repeat_a_stale_answer() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    write_ledger(&service.work_items_path, vec![item("wi_failed", WorkItemState::Failed, 10)]);
    let unseen = listed(&service, "wi_failed").await.unwrap();
    assert_eq!((unseen.holder.as_str(), unseen.next_step.as_str()), ("foundry", UNSEEN));
    assert_eq!(unseen.investigation_id, "");

    pass(&service).await;
    let held = listed(&service, "wi_failed").await.unwrap();
    assert_eq!(
        (held.holder.as_str(), held.next_step.as_str()),
        ("foundry", "A repair is queued.")
    );
    assert_eq!(held.investigation_id, only(&service).await.id);
    let child = repairs(&service).remove(0);
    assert_eq!(listed(&service, &child.id).await, None, "a queued item has not stopped");

    // A journal nobody can read does not touch a read of the ledger.
    foundry_sdk::files::write(home.path().join("executive.json"), "not json").unwrap();
    assert_eq!(listed(&service, "wi_failed").await.unwrap(), held);

    let mut store = ledger(&service);
    store.find_mut("wi_failed").unwrap().reason = "it stopped again".into();
    store.save(&service.work_items_path).unwrap();
    assert_eq!(listed(&service, "wi_failed").await.unwrap().next_step, UNSEEN);
}

#[tokio::test(start_paused = true)]
async fn an_unreadable_policy_hands_stopped_work_to_the_owner_and_says_what_to_repair() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    write_ledger(&service.work_items_path, vec![item("wi_failed", WorkItemState::Failed, 10)]);
    set_policy(home.path(), "not json");
    pass(&service).await;
    let care = listed(&service, "wi_failed").await.unwrap();
    assert_eq!(care.holder, "owner");
    assert!(care.next_step.contains("executive-policy.json"), "{}", care.next_step);
}

/// The payloads of the executive updates sent since the last call.
fn updates(watch: &mut tokio::sync::broadcast::Receiver<Event>) -> Vec<serde_json::Value> {
    std::iter::from_fn(|| watch.try_recv().ok())
        .filter(|event| event.event_type == EventType::ExecutiveInvestigationUpdated)
        .map(|event| event.payload)
        .collect()
}

#[tokio::test(start_paused = true)]
async fn a_pass_that_changes_who_holds_items_says_so_once_on_watch() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    let mut watch = service.ctx.event_tx.subscribe();
    write_ledger(
        &service.work_items_path,
        vec![
            item("wi_failed", WorkItemState::Failed, 10),
            item("wi_second", WorkItemState::Failed, 11),
            item("wi_landed", WorkItemState::Landed, 12),
        ],
    );
    set_policy(home.path(), r#"{"self_heal": false}"#);
    pass(&service).await;
    let told = |ids: &[&str]| serde_json::json!({"investigation_id": "", "state": "", "work_item_ids": ids});
    assert_eq!(updates(&mut watch), [told(&["wi_failed", "wi_second"])]);

    pass(&service).await;
    assert_eq!(updates(&mut watch), [] as [serde_json::Value; 0]);

    // Only the item that stopped again is news.
    let mut store = ledger(&service);
    store.find_mut("wi_second").unwrap().settle_failed("failed again", at(20));
    store.save(&service.work_items_path).unwrap();
    pass(&service).await;
    assert_eq!(updates(&mut watch), [told(&["wi_second"])]);
}

#[tokio::test(start_paused = true)]
async fn a_failed_run_that_a_later_one_overtook_settles_naming_it() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    let digest =
        |id: &str, state, second| run(id, EventType::OpsDigestStarted, "system", state, second);
    let mut advised = digest("wi_advised", WorkItemState::Failed, 1);
    advised.unresolved_advisory = Some("CVE-1".into());
    let mut store_items = vec![
        advised,
        digest("wi_old", WorkItemState::Failed, 2),
        digest("wi_good", WorkItemState::Landed, 10),
        digest("wi_newer", WorkItemState::Failed, 20),
        failed("wi_other", EventType::CommitDigestStarted, "system", 3),
        advance_of("a", "wi_advance_a", 4),
    ];
    let mut other_campaign = advance_of("b", "wi_advance_b", 12);
    other_campaign.state = WorkItemState::Landed;
    store_items.push(other_campaign);
    save(&service, vec![campaign("a", CampaignStatus::Paused)]);
    write_ledger(&service.work_items_path, store_items);
    pass(&service).await;
    let after = ledger(&service);
    let old = after.find("wi_old").unwrap();
    assert_eq!(old.state, WorkItemState::Landed);
    assert!(old.reason.contains("wi_good"), "{}", old.reason);
    for id in ["wi_advised", "wi_newer", "wi_other", "wi_advance_a"] {
        assert_eq!(after.find(id).unwrap().state, WorkItemState::Failed, "{id}");
    }
    assert_eq!(repairs(&service).len(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_stopped_campaign_is_advanced_twice_at_most_and_never_twice_for_one_try() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    save(&service, vec![campaign("ship", CampaignStatus::Active)]);
    write_ledger(&service.work_items_path, vec![advance_of("ship", "wi_advance", 1)]);

    pass(&service).await;
    service
        .executive
        .edit(|records| {
            // As if the daemon had stopped before it noted the admission.
            records[0].standing.attempts[0].item = None;
            records[0].update("investigating", "Starting repair 1.".into());
            Ok(((), true))
        })
        .await
        .unwrap();
    pass(&open(home.path())).await;
    let first = advances(&service);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].campaign_name(), Some("ship"));
    assert_eq!(first[0].root_type(), Some(&EventType::CampaignAdvanceRequested));

    fail_long_ago(&service, &first[0].id, "the provider is down");
    pass(&service).await;
    let second = advances(&service);
    assert_eq!(second.len(), 2);
    fail_long_ago(&service, &second[1].id, "the provider is still down");
    pass(&service).await;

    let asked = only(&service).await;
    assert_eq!(asked.state, "needs_attention");
    assert_eq!(
        asked.question.as_ref().unwrap().text,
        "Should Foundry keep trying to continue ship?"
    );
    assert_eq!(advances(&service).len(), 2, "two attempts, then a question");
    answer(&service, &asked, "retry", "Use the other provider.").await.unwrap();
    pass(&service).await;
    assert_eq!(advances(&service).len(), 3);
    let decisions = stored(&service, "ship").owner_decisions;
    assert_eq!(decisions.last().unwrap().decision, "Use the other provider.");
}

#[tokio::test(start_paused = true)]
async fn failed_releases_put_one_question_and_run_again_only_when_told_to() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    let release = |id: &str, second| failed(id, EventType::ReleaseRequested, "sample", second);
    write_ledger(&service.work_items_path, vec![release("wi_one", 1), release("wi_two", 5)]);
    pass(&service).await;
    pass(&open(home.path())).await;
    let asked = only(&service).await;
    let question = asked.question.clone().unwrap();
    assert_eq!(question.text, "Should Foundry start the release in sample again?");
    assert!(question.background.contains("failed 2 times"), "{}", question.background);
    assert_eq!(ledger(&service).items.len(), 2, "a release is never repeated unasked");
    let care = listed(&service, "wi_one").await;
    assert_eq!(care, None.or(listed(&service, "wi_two").await), "one question covers both");

    answer(&service, &asked, "repeat", "").await.unwrap();
    // The daemon may stop after it carried the answer out and before it says so.
    pass(&service).await;
    pass(&open(home.path())).await;
    let after = ledger(&service);
    assert_eq!(after.items.len(), 3);
    let again = &after.items[2];
    assert_eq!((again.kind, again.state), (WorkItemKind::Release, WorkItemState::Queued));
    for id in ["wi_one", "wi_two"] {
        let old = after.find(id).unwrap();
        assert_eq!(old.state, WorkItemState::Cancelled);
        assert!(old.reason.contains(&again.id), "{}", old.reason);
    }
    assert_eq!(only(&service).await.state, "completed");
}

#[tokio::test(start_paused = true)]
async fn closing_a_failed_release_only_closes_it_and_words_alone_ask_again() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    write_ledger(
        &service.work_items_path,
        vec![failed("wi_one", EventType::ReleaseRequested, "sample", 1)],
    );
    pass(&service).await;
    answer(&service, &only(&service).await, "", "I do not know.").await.unwrap();
    pass(&service).await;
    let asked = only(&service).await;
    assert_eq!(asked.state, "needs_attention");
    assert!(
        asked
            .question
            .as_ref()
            .unwrap()
            .background
            .contains("choose one of the options")
    );
    answer(&service, &asked, "close", "").await.unwrap();
    pass(&service).await;
    let after = ledger(&service);
    assert_eq!(after.items.len(), 1);
    assert_eq!(after.items[0].state, WorkItemState::Cancelled);
}

#[tokio::test(start_paused = true)]
async fn old_failures_never_arrive_as_a_burst_of_questions() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    let blocked = |n: i64| item(&format!("wi_{n}"), WorkItemState::NeedsDecision, n);
    write_ledger(&service.work_items_path, (1..=8).map(blocked).collect());
    let asking = async || {
        let views = service.executive.list().await.unwrap();
        let asked = views.iter().filter(|view| view.state == "needs_attention").count();
        (views.len(), asked)
    };
    pass(&service).await;
    assert_eq!(asking().await, (8, 3));
    pass(&open(home.path())).await;
    assert_eq!(asking().await, (8, 3), "also after a restart");
    let waiting = listed(&service, "wi_8").await.unwrap();
    assert_eq!(waiting.holder, "foundry");
    assert!(
        waiting.next_step.contains("answered earlier questions"),
        "{}",
        waiting.next_step
    );
    assert_eq!(listed(&service, "wi_1").await.unwrap().holder, "owner");

    let first = service.executive.list().await.unwrap().into_iter().next().unwrap();
    answer(&service, &first, "retry", "Take the second design.").await.unwrap();
    pass(&service).await;
    let child = repairs(&service).remove(0);
    assert!(child.objective.contains("Take the second design."));
    pass(&service).await;
    assert_eq!(asking().await, (8, 3), "the next question takes the free place");
}

#[tokio::test(start_paused = true)]
async fn a_repair_without_a_place_says_that_it_waits_its_turn() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    let stopped = |n: i64| item(&format!("wi_{n}"), WorkItemState::Failed, n);
    write_ledger(&service.work_items_path, (1..=5).map(stopped).collect());
    pass(&service).await;
    let waiting: Vec<_> = service
        .executive
        .list()
        .await
        .unwrap()
        .into_iter()
        .filter(|view| view.state == "queued")
        .map(|view| view.updates.last().unwrap().detail.clone())
        .collect();
    let turn = "Waiting its turn. Foundry works on 2 things at a time, oldest first.";
    assert_eq!(waiting, [turn, turn, turn]);
}

#[tokio::test(start_paused = true)]
async fn blocked_work_can_be_released_or_closed_from_its_question() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    let mut waiting = item("wi_waiting", WorkItemState::NeedsDecision, 2);
    waiting.started_at = None;
    waiting.depends_on = vec!["wi_gone".into()];
    waiting.pending_root = Some(root(
        EventType::ExecutionRequested,
        "sample",
        json!({"project":"sample","workflow":"task","prompt":"objective"}),
    ));
    write_ledger(
        &service.work_items_path,
        vec![item("wi_gone", WorkItemState::Cancelled, 1), waiting],
    );
    pass(&service).await;
    let asked = only(&service).await;
    let options: Vec<_> =
        asked.question.as_ref().unwrap().options.iter().map(|o| o.id.as_str()).collect();
    assert_eq!(options, ["release", "close"]);
    answer(&service, &asked, "release", "").await.unwrap();
    pass(&service).await;
    let released = ledger(&service).find("wi_waiting").unwrap().clone();
    assert_eq!(released.state, WorkItemState::Queued);
    assert_eq!(released.depends_on, Vec::<String>::new());
    assert_eq!(only(&service).await.state, "completed");
}
