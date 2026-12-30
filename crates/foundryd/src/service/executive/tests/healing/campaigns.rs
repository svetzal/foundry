//! Active campaigns that are blocked or stand still, with or without a
//! stopped work item that says so.
use super::super::super::{
    care::Holder,
    heal::{Attempt, Standing, match_records, recheck_wait},
    obligations::Need,
    policy::ExecutivePolicy,
};
use super::care::{World, advance_of, advances, fail_long_ago, holder};
use super::*;
use foundry_sdk::recovery::{RecoveryKind, RecoveryResolution, RecoveryState};

/// One thing that is different about a world.
type Change = fn(&mut World);

/// Long after any run of these tests, so nothing recorded here is ever due.
const FAR_FUTURE: i64 = 4_000_000_000;
const DNS: &str = "The formation agent failed 3 times: could not resolve the provider.";
const MOVED: &str = "The done gate runs scripts/check.sh, which is not there.";

fn recovery(id: &str, kind: RecoveryKind, detail: &str, second: i64) -> RecoveryState {
    RecoveryState {
        id: id.into(),
        kind,
        detail: detail.into(),
        recorded_at: at(second),
        resolution: None,
    }
}

fn blocked(state: RecoveryState) -> Campaign {
    let mut ship = campaign("ship", CampaignStatus::Active);
    ship.recovery = Some(state);
    ship
}

fn edit(service: &FoundryService, change: impl FnOnce(&mut Campaign)) {
    let mut ship = stored(service, "ship");
    change(&mut ship);
    save(service, vec![ship]);
}

/// A landed advance or cycle of `ship`, settled at `second`.
fn landed(id: &str, second: i64) -> WorkItem {
    let mut advance = advance_of("ship", id, second - 1);
    advance.state = WorkItemState::Landed;
    advance
}

/// End the advance `id` as landed, as every formation that ran to its end does.
fn land(service: &FoundryService, id: &str) {
    fail_long_ago(service, id, "workflow completed");
    let mut store = ledger(service);
    store.find_mut(id).unwrap().state = WorkItemState::Landed;
    store.save(&service.work_items_path).unwrap();
}

/// Let the newest recheck end by finding the campaign blocked again.
fn block_again(service: &FoundryService, id: &str, kind: RecoveryKind, detail: &str) {
    land(service, &advances(service).last().unwrap().id);
    edit(service, |ship| ship.recovery = Some(recovery(id, kind, detail, 50)));
}

fn evidence(service: &FoundryService) -> Vec<String> {
    stored(service, "ship").recovery.unwrap().resolution.unwrap().evidence
}

/// What a pass over `world` finds that Foundry owes, by key.
fn owed(world: &World) -> Vec<(String, bool)> {
    let obligations = world.survey().sensed.obligations;
    obligations.into_iter().map(|owed| (owed.key, owed.busy)).collect()
}

#[tokio::test(start_paused = true)]
async fn an_outage_is_rechecked_twice_under_one_record_and_then_the_owner_is_asked() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    // How the agent named a name server that did not answer for a moment.
    let kind = RecoveryKind::CapabilityUnavailable;
    write_ledger(&service.work_items_path, vec![landed("wi_formation", 10)]);
    save(&service, vec![blocked(recovery("r1", kind, DNS, FAR_FUTURE))]);

    pass(&service).await;
    let waiting = only(&service).await;
    assert_eq!(waiting.state, "waiting");
    assert_eq!(waiting.title, "The campaign ship is blocked");
    assert!(waiting.updates.last().unwrap().detail.contains("15 minutes"));
    assert_eq!(advances(&service).len(), 0);

    edit(&service, |ship| ship.recovery = Some(recovery("r1", kind, DNS, 50)));
    pass(&service).await;
    pass(&open(home.path())).await;
    assert_eq!(advances(&service).len(), 1);
    assert!(evidence(&service)[0].contains("Nobody reported a change"));
    assert_eq!(only(&service).await.state, "waiting");

    block_again(&service, "r2", kind, DNS);
    pass(&service).await;
    assert_eq!(advances(&service).len(), 2, "a new recovery is the same obligation");
    block_again(&service, "r3", kind, DNS);
    pass(&service).await;
    pass(&open(home.path())).await;
    assert_eq!(advances(&service).len(), 2, "two attempts, then a question");
    let asked = only(&service).await;
    assert_eq!(asked.state, "needs_attention");
    let question = asked.question.clone().unwrap();
    assert_eq!(question.text, "Is what blocks the campaign ship fixed?");
    assert!(question.background.contains("tried 2 times"), "{}", question.background);
    assert!(question.background.contains(DNS), "{}", question.background);

    answer(&service, &asked, "retry", "The resolver is back.").await.unwrap();
    pass(&service).await;
    assert_eq!(advances(&service).len(), 3);
    assert_eq!(evidence(&service), ["The resolver is back."]);
    for id in ["r4", "r5"] {
        block_again(&service, id, kind, DNS);
        pass(&service).await;
    }
    assert_eq!(advances(&service).len(), 4, "the owner allowed two more");
    assert_eq!(only(&service).await.state, "needs_attention");
    assert_eq!(stored(&service, "ship").owner_decisions.len(), 0);
}

#[tokio::test(start_paused = true)]
async fn an_unmet_condition_is_asked_about_at_once_and_again_after_a_failed_try() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    let kind = RecoveryKind::UnmetPrecondition;
    write_ledger(&service.work_items_path, vec![landed("wi_formation", 10)]);
    save(&service, vec![blocked(recovery("r1", kind, MOVED, FAR_FUTURE))]);

    pass(&service).await;
    let asked = only(&service).await;
    pass(&open(home.path())).await;
    assert_eq!(only(&service).await, asked, "it is asked once");
    let question = asked.question.clone().unwrap();
    assert_eq!(question.background, MOVED);
    let options: Vec<_> = question.options.iter().map(|o| (&*o.id, &*o.label)).collect();
    assert_eq!(options, [("retry", "It is fixed, try again"), ("close", "Leave it")]);
    assert_eq!(advances(&service).len(), 0);

    answer(&service, &asked, "retry", "").await.unwrap();
    pass(&service).await;
    assert_eq!(advances(&service).len(), 1);
    assert_eq!(evidence(&service), ["The owner says that this is fixed."]);
    assert_eq!(stored(&service, "ship").owner_decisions.len(), 0, "a recheck decides nothing");

    block_again(&service, "r2", kind, "The script needs a tool.");
    pass(&service).await;
    assert_eq!(advances(&service).len(), 1, "one try for one answer");
    let again = only(&service).await;
    assert_eq!(again.question.as_ref().unwrap().background, "The script needs a tool.");

    answer(&service, &again, "close", "").await.unwrap();
    pass(&service).await;
    pass(&service).await;
    assert_eq!(stored(&service, "ship").status, CampaignStatus::Paused);
    let done = only(&service).await;
    assert_eq!(done.state, "completed");
    assert_eq!(done.outcome, "Paused the campaign ship as you asked.");
    assert_eq!(advances(&service).len(), 1);
}

/// Waiting never shortens a prompt, so there is no recheck: the owner is asked
/// at once, in words that say what to run.
#[tokio::test(start_paused = true)]
async fn an_over_limit_prompt_is_asked_about_at_once_and_never_retried() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    let detail = foundry_sdk::campaign::FormationPromptOverLimit {
        campaign: "ship".into(),
        bytes: 33_244,
        limit: 32_768,
    }
    .to_string();
    write_ledger(&service.work_items_path, vec![landed("wi_formation", 10)]);
    let state = recovery("r1", RecoveryKind::UnmetPrecondition, &detail, 50);
    save(&service, vec![blocked(state)]);

    pass(&service).await;
    pass(&open(home.path())).await;

    assert_eq!(advances(&service).len(), 0, "long past every recheck wait");
    let asked = only(&service).await;
    assert_eq!(asked.state, "needs_attention");
    assert!(asked.updates.iter().all(|update| !update.detail.contains("pass by itself")));
    let question = asked.question.unwrap();
    assert_eq!(question.text, "Is what blocks the campaign ship fixed?");
    assert_eq!(question.background, detail, "the owner reads every word");
}

#[test]
fn a_recheck_waits_a_quarter_of_an_hour_and_then_an_hour_unless_the_owner_asked() {
    let need = |state| Need::Recover {
        campaign: "ship".into(),
        recovery: state,
    };
    let pending = need(recovery("r1", RecoveryKind::EnvironmentUnavailable, DNS, 0));
    let tried = |attempts: usize, allowed| Standing {
        attempts: vec![Attempt::default(); attempts],
        allowed,
        ..Standing::default()
    };
    for (standing, second, waits) in [
        (tried(0, None), 899, true),
        (tried(0, None), 900, false),
        (tried(1, None), 3599, true),
        (tried(1, None), 3600, false),
        (tried(2, Some(4)), 1, false),
        (tried(3, Some(4)), 1, true),
    ] {
        let wait = recheck_wait(&standing, &pending, at(second));
        assert_eq!(wait.is_some(), waits, "{} at {second}", standing.attempts.len());
    }
    let mut resolved = recovery("r1", RecoveryKind::EnvironmentUnavailable, DNS, 0);
    resolved.resolution = Some(RecoveryResolution {
        evidence: vec![],
        resolved_at: at(1),
    });
    assert_eq!(recheck_wait(&tried(0, None), &need(resolved), at(2)), None);
}

#[tokio::test(start_paused = true)]
async fn a_stop_between_the_recheck_and_its_advance_starts_the_advance_once() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    // Its first formation failed, so it has no cycle and no ledger work left.
    let mut ship = blocked(recovery("r1", RecoveryKind::RunnerUnavailable, DNS, 50));
    ship.cycles_completed = 0;
    save(&service, vec![ship]);
    pass(&service).await;
    let trace = advances(&service)[0].trace_id.clone();

    write_ledger(&service.work_items_path, vec![]);
    service
        .executive
        .edit(|records| {
            records[0].standing.attempts[0].item = None;
            records[0].update("investigating", "Starting repair 1.".into());
            Ok(((), true))
        })
        .await
        .unwrap();
    pass(&open(home.path())).await;
    assert_eq!(only(&service).await.state, "waiting", "the advance may be on its way");
    assert_eq!(advances(&service).len(), 0);

    edit(&service, |ship| {
        let resolution = ship.recovery.as_mut().unwrap().resolution.as_mut().unwrap();
        resolution.resolved_at = at(60);
    });
    pass(&open(home.path())).await;
    pass(&open(home.path())).await;
    let started = advances(&service);
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].trace_id, trace, "the reserved attempt, not another one");
}

#[tokio::test(start_paused = true)]
async fn a_recovery_somebody_else_resolved_first_is_left_alone() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    let seen = recovery("r1", RecoveryKind::RunnerUnavailable, DNS, 50);
    let mut resolved = seen.clone();
    resolved.resolution = Some(RecoveryResolution {
        evidence: vec!["The operator checked.".into()],
        resolved_at: at(60),
    });
    save(&service, vec![blocked(resolved)]);
    let started = service
        .recheck_blocked_campaign("ship", &seen, "Foundry checks.".into(), "t".into())
        .await
        .unwrap();
    assert_eq!(started, None);
    assert_eq!(advances(&service).len(), 0);
    assert_eq!(evidence(&service), ["The operator checked."]);
}

#[tokio::test(start_paused = true)]
async fn a_campaign_that_moves_on_completes_the_record_with_an_outcome() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    save(
        &service,
        vec![blocked(recovery(
            "r1",
            RecoveryKind::RunnerUnavailable,
            DNS,
            50,
        ))],
    );
    pass(&service).await;
    land(&service, &advances(&service)[0].id);
    let mut store = ledger(&service);
    let mut cycle = item("wi_cycle", WorkItemState::Running, FAR_FUTURE);
    cycle.kind = WorkItemKind::CampaignCycle;
    cycle.source = Some(WorkSource::campaign("ship", 3));
    store.items.push(cycle);
    store.save(&service.work_items_path).unwrap();
    edit(&service, |ship| ship.cycles_completed = 3);

    pass(&service).await;
    let done = only(&service).await;
    assert_eq!((&*done.state, &*done.outcome), ("completed", "Started ship again."));
}

#[tokio::test(start_paused = true)]
async fn a_recheck_that_failed_is_no_outcome_when_somebody_else_ends_the_campaign() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    let kind = RecoveryKind::RunnerUnavailable;
    save(&service, vec![blocked(recovery("r1", kind, DNS, 50))]);
    pass(&service).await;
    land(&service, &advances(&service)[0].id);
    edit(&service, |ship| {
        ship.recovery = Some(recovery("r2", kind, DNS, FAR_FUTURE));
        ship.status = CampaignStatus::Cancelled;
    });
    pass(&service).await;
    let done = only(&service).await;
    assert_eq!((&*done.state, &*done.outcome), ("completed", ""));
}

#[tokio::test(start_paused = true)]
async fn a_campaign_nothing_continues_is_advanced_and_leave_it_pauses_it() {
    let home = foundry_sdk::test_support::MemoryDir::new();
    let service = open(home.path());
    write_ledger(&service.work_items_path, vec![landed("wi_cycle", 2)]);
    save(&service, vec![campaign("ship", CampaignStatus::Active)]);
    pass(&service).await;
    pass(&open(home.path())).await;
    assert_eq!(advances(&service).len(), 1);
    let view = only(&service).await;
    assert_eq!((&*view.title, &*view.state), ("The campaign ship has stopped", "waiting"));

    for _ in 0..2 {
        fail_long_ago(&service, &advances(&service).last().unwrap().id, "red");
        pass(&service).await;
    }
    let asked = only(&service).await;
    assert_eq!(asked.state, "needs_attention");
    answer(&service, &asked, "close", "").await.unwrap();
    pass(&service).await;
    assert_eq!(stored(&service, "ship").status, CampaignStatus::Paused);
    assert!(ledger(&service).items.iter().all(|item| !item.state.is_open()));
    assert_eq!(only(&service).await.state, "completed");
}

#[test]
fn only_a_started_campaign_with_budget_and_no_recent_work_counts_as_idle() {
    let mut world = World::new(vec![landed("wi_cycle", 10)]);
    let idle = campaign("ship", CampaignStatus::Active);
    let mut keys = |change: fn(&mut World)| {
        world.items = vec![landed("wi_cycle", 10)];
        world.campaigns = vec![idle.clone()];
        world.policy = ExecutivePolicy::default();
        world.registry_skip(None);
        change(&mut world);
        owed(&world)
    };
    assert_eq!(keys(|_| {}), [("advance:ship".to_owned(), false)]);
    let quiet: [(&str, Change); 8] = [
        ("never started", |w| w.campaigns[0].cycles_completed = 0),
        ("budget spent", |w| w.campaigns[0].cycles_completed = 6),
        ("initiative member", |w| w.campaigns[0].initiative = Some("big".into())),
        ("paused", |w| w.campaigns[0].status = CampaignStatus::Paused),
        ("settled just now", |w| w.items.push(landed("wi_new", 999_500))),
        ("excluded", |w| {
            w.policy.self_heal_excluded_projects = vec!["sample".into()];
        }),
        ("skipped", |w| w.registry_skip(Some("on hold"))),
        ("unregistered", |w| w.campaigns[0].project = "elsewhere".into()),
    ];
    for (why, change) in quiet {
        assert_eq!(keys(change), [], "{why}");
    }
    let queued = keys(|w| {
        let mut next = item("wi_next", WorkItemState::Queued, 20);
        next.source = Some(WorkSource::campaign("ship", 3));
        w.items.push(next);
    });
    assert_eq!(queued, []);
}

#[test]
fn a_campaign_whose_last_work_the_owner_cancelled_is_asked_about_first() {
    let mut last = landed("wi_cycle", 10);
    last.state = WorkItemState::Cancelled;
    last.operator_action = Some(foundry_sdk::work_item::WorkItemOperatorAction {
        command: "cancel".into(),
        origin: "stacey-mac".into(),
        previous_state: WorkItemState::Queued,
        previous_reason: "ready".into(),
        previous_settled_at: None,
    });
    let mut world = World::new(vec![last]);
    world.campaigns = vec![campaign("ship", CampaignStatus::Active)];
    assert!(world.survey().sensed.obligations[0].asks_first());
}

#[test]
fn only_missing_evidence_or_an_unmet_condition_waits_for_the_owner() {
    for (kind, asks) in [
        (RecoveryKind::RunnerUnavailable, false),
        (RecoveryKind::EnvironmentUnavailable, false),
        (RecoveryKind::CapabilityUnavailable, false),
        (RecoveryKind::AccessUnavailable, false),
        (RecoveryKind::MissingEvidence, true),
        (RecoveryKind::UnmetPrecondition, true),
    ] {
        let need = Need::Recover {
            campaign: "ship".into(),
            recovery: recovery("r1", kind, DNS, 50),
        };
        assert_eq!(need.waits_for_a_fix().is_some(), asks, "{kind}");
    }
}

#[test]
fn stopped_work_of_a_blocked_campaign_belongs_to_its_one_obligation() {
    let mut cycle = item("wi_cycle", WorkItemState::Preserved, 5);
    cycle.kind = WorkItemKind::CampaignCycle;
    cycle.source = Some(WorkSource::campaign("ship", 2));
    let mut world = World::new(vec![advance_of("ship", "wi_advance", 1), cycle]);
    let state = recovery("r1", RecoveryKind::AccessUnavailable, "No login.", 50);
    world.campaigns = vec![blocked(state.clone())];
    let obligations = world.survey().sensed.obligations;
    assert_eq!(obligations.len(), 1);
    assert_eq!(obligations[0].key, "recovery:ship:2");
    assert_eq!(obligations[0].open.len(), 2);
    let record = world.care("wi_cycle").investigation_id;
    assert!(record.is_some() && record == world.care("wi_advance").investigation_id);

    world.policy.self_heal_excluded_projects = vec!["sample".into()];
    assert_eq!(owed(&world), []);
    assert_eq!(holder(&world, "wi_cycle"), Holder::Owner);

    world.policy = ExecutivePolicy::default();
    for change in [
        (|ship| ship.initiative = Some("big".into())) as fn(&mut Campaign),
        |ship| ship.status = CampaignStatus::Paused,
    ] {
        world.campaigns = vec![blocked(state.clone())];
        change(&mut world.campaigns[0]);
        assert_eq!(owed(&world), []);
        assert_eq!(holder(&world, "wi_cycle"), Holder::Owner);
    }
}

#[test]
fn a_failed_recheck_stays_with_its_record_and_is_not_taken_for_settled() {
    let mut state = recovery("r1", RecoveryKind::RunnerUnavailable, DNS, 50);
    state.resolution = Some(RecoveryResolution {
        evidence: vec!["Back.".into()],
        resolved_at: at(60),
    });
    let mut recheck = advance_of("ship", "wi_recheck", 999_900);
    let root = recheck.started_root.as_mut().unwrap();
    root.payload["operator_origin"] = json!(EXECUTIVE_AUTHORITY);
    let mut world = World::new(vec![recheck]);
    world.campaigns = vec![blocked(state)];
    let survey = world.survey();
    let owed = &survey.sensed.obligations[0];
    assert_eq!((owed.key.as_str(), owed.busy), ("advance:ship", false));
    let mut record = super::super::super::store::Record::queued(ExecutiveInvestigation {
        id: "record".into(),
        origin: "standing".into(),
        ..Default::default()
    });
    record.standing.key = "recovery:ship:2".into();
    record.standing.attempts = vec![Attempt {
        item: Some("wi_recheck".into()),
        ..Attempt::default()
    }];
    let mut records = vec![record];
    let (dealt, _) = match_records(&mut records, &survey);
    assert_eq!((records.len(), dealt[0].record()), (1, Some("record")));
}

#[test]
fn an_old_recovery_says_nothing_about_a_campaign_that_has_moved_since() {
    let mut state = recovery("r1", RecoveryKind::RunnerUnavailable, DNS, 50);
    state.resolution = Some(RecoveryResolution {
        evidence: vec!["Back.".into()],
        resolved_at: at(60),
    });
    let mut world = World::new(vec![landed("wi_recheck", 71), landed("wi_cycle", 81)]);
    world.campaigns = vec![blocked(state)];
    assert_eq!(owed(&world), [("advance:ship".to_owned(), false)]);
    world.items[1].state = WorkItemState::Running;
    assert_eq!(owed(&world), []);
    world.items.pop();
    world.items[0].state = WorkItemState::Running;
    assert_eq!(owed(&world), [("recovery:ship:2".to_owned(), true)]);
}

#[tokio::test(start_paused = true)]
async fn an_instruction_that_follows_the_campaign_adds_no_second_question() {
    let kinds = [
        (RecoveryKind::RunnerUnavailable, 1, "waiting"),
        (RecoveryKind::MissingEvidence, 0, "needs_attention"),
    ];
    for (kind, started, followed_state) in kinds {
        let home = foundry_sdk::test_support::MemoryDir::new();
        let service = open(home.path());
        save(&service, vec![blocked(recovery("r1", kind, DNS, 50))]);
        followed(&service, "campaign", "ship", "").await;
        pass(&service).await;
        assert_eq!(advances(&service).len(), started, "{kind}");
        let views = service.executive.list().await.unwrap();
        assert_eq!(views.len(), 1 + started, "{kind}: {views:?}");
        let instruction = views.iter().find(|view| view.origin == "operator").unwrap();
        assert_eq!(instruction.state, followed_state, "{kind}");
    }
}
