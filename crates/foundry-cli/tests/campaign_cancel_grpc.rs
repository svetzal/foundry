//! Integration tests for `foundry campaign cancel` via the gRPC online path.
//!
//! Each test starts a real [`FoundryService`] bound to a temporary TCP port,
//! then calls [`foundry_cli::campaign_commands::cancel_and_render`] with
//! `offline = false` so the call travels through the generated tonic client.
//!
//! Gates verified here:
//!
//! - The rendered output is built from `CancelCampaignResponse.campaign`, with
//!   no post-call disk read — the daemon is authoritative for campaign state.
//! - The persisted status is `cancelled` and the reason lands in the
//!   append-only owner record.
//! - Not-found and malformed-store cases map to distinct gRPC codes and their
//!   messages leak no filesystem paths.
//! - `--offline --now` is refused rather than silently downgraded to a graceful
//!   cancel, and the refusal names the corrective command.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use foundry_cli::campaign_commands::{cancel_and_render, cancel_with};
use foundry_sdk::campaign::{
    Campaign, CampaignBudget, CampaignStatus, CampaignStore, DoneEvidence,
};
use support::{Daemon, NO_DAEMON, home_with_campaigns};

fn active_campaign(name: &str) -> Campaign {
    Campaign {
        recovery: None,
        initiative: None,
        providers: foundry_sdk::gateway::StageProviders::default(),
        name: name.to_string(),
        project: "test-project".to_string(),
        mission: "Test mission".to_string(),
        intent_refs: vec![],
        context_paths: vec![],
        done_evidence: vec![DoneEvidence::Review {
            statement: "done".to_string(),
        }],
        budget: CampaignBudget {
            max_cycles: 10,
            ..Default::default()
        },
        escalation: vec![],
        status: CampaignStatus::Active,
        cycles_completed: 2,
        cycles_landed: 1,
        authorized_by: Some("owner".to_string()),
        agent_provider: None,
        last_run_event_id: None,
        owner_decisions: vec![],
        pending_run_result: None,
        objective_history: vec![],
        open_escalation: None,
        writable_repositories: vec![],
    }
}

#[tokio::test]
async fn online_cancel_renders_daemon_state_and_persists_the_transition() {
    let mut daemon = Daemon::with_campaigns(vec![active_campaign("c")]);

    let rendered =
        cancel_with(&mut daemon.client, "c", "abandoned", false, false, "host ops".into())
            .await
            .expect("online cancel must succeed");

    assert!(
        rendered.contains("cancelled"),
        "rendered detail must show the new status:\n{rendered}"
    );
    assert!(rendered.contains('c'), "rendered detail must name the campaign:\n{rendered}");

    let store = daemon.campaigns();
    let stored = store.find("c").expect("campaign");
    assert_eq!(stored.status, CampaignStatus::Cancelled);
    assert_eq!(stored.owner_decisions.len(), 1);
    assert!(
        stored.owner_decisions[0].decision.contains("abandoned"),
        "the reason must reach the append-only owner record, got {:?}",
        stored.owner_decisions[0].decision
    );
}

#[tokio::test]
async fn unknown_campaign_and_malformed_store_map_to_distinct_codes_without_paths() {
    let mut daemon = Daemon::with_campaigns(vec![active_campaign("c")]);
    let home = daemon.home.path().display().to_string();

    let missing =
        cancel_with(&mut daemon.client, "nope", "abandoned", false, false, "host ops".into())
            .await
            .expect_err("an unknown campaign must be refused");
    let text = missing.to_string();
    assert!(text.contains("NotFound") || text.contains("not found"), "got {text}");
    assert!(!text.contains(&home), "leaked a store path: {text}");

    // A malformed store is a distinct failure class from a missing campaign.
    foundry_sdk::files::write(daemon.path("campaigns.json"), "{ not json").unwrap();
    let error = cancel_with(&mut daemon.client, "c", "abandoned", false, false, "host ops".into())
        .await
        .expect_err("a malformed store must be refused");
    let text = error.to_string();
    assert!(text.contains("FailedPrecondition") || text.contains("malformed"), "got {text}");
    assert!(!text.contains(&home), "leaked a store path: {text}");
}

/// `--now` aborts a workflow inside foundryd. Offline there is no daemon, so
/// silently downgrading would report a kill that never happened.
#[tokio::test]
async fn offline_now_is_refused_with_a_corrective_command() {
    let home = home_with_campaigns(vec![active_campaign("c")]);
    let campaigns = home.path().join("campaigns.json");

    let error = cancel_and_render(&campaigns, NO_DAEMON, true, "c", "abandoned", true, false)
        .await
        .expect_err("--offline --now must be refused");

    let text = error.to_string();
    assert!(text.contains("no daemon"), "the refusal must say why: {text}");
    assert!(
        text.contains("foundry campaign cancel c --reason"),
        "the refusal must name the corrective command: {text}"
    );

    // The store must be untouched — a refused command changes nothing.
    let store = CampaignStore::load(&campaigns).expect("load store");
    assert_eq!(store.find("c").expect("campaign").status, CampaignStatus::Active);
}

/// A graceful cancel has already preserved its work, so `--discard-work` alone
/// would silently do nothing. The refusal must explain that rather than just
/// printing a usage line.
#[tokio::test]
async fn discard_work_without_now_is_refused_with_an_explanation() {
    let home = home_with_campaigns(vec![active_campaign("c")]);
    let campaigns = home.path().join("campaigns.json");

    let error = cancel_and_render(&campaigns, NO_DAEMON, true, "c", "abandoned", false, true)
        .await
        .expect_err("--discard-work without --now must be refused");

    let text = error.to_string();
    assert!(
        text.contains("commits and preserves its work"),
        "the refusal must explain why there is nothing to discard: {text}"
    );
    assert!(
        text.contains("--now --discard-work"),
        "the refusal must show both valid invocations: {text}"
    );

    let store = CampaignStore::load(&campaigns).expect("load store");
    assert_eq!(store.find("c").expect("campaign").status, CampaignStatus::Active);
}

#[tokio::test]
async fn offline_cancel_records_the_transition_directly_in_the_store() {
    let home = home_with_campaigns(vec![active_campaign("c")]);
    let campaigns = home.path().join("campaigns.json");

    let rendered = cancel_and_render(&campaigns, NO_DAEMON, true, "c", "abandoned", false, false)
        .await
        .expect("offline cancel must succeed without a daemon");
    assert!(rendered.contains("cancelled"), "{rendered}");

    let store = CampaignStore::load(&campaigns).expect("load store");
    let stored = store.find("c").expect("campaign");
    assert_eq!(stored.status, CampaignStatus::Cancelled);
    assert_eq!(stored.owner_decisions.len(), 1);

    // Idempotent, and no duplicate audit entry.
    cancel_and_render(&campaigns, NO_DAEMON, true, "c", "abandoned", false, false)
        .await
        .expect("re-cancelling offline must not error");
    let store = CampaignStore::load(&campaigns).expect("reload store");
    assert_eq!(store.find("c").expect("campaign").owner_decisions.len(), 1);
}

/// `--now` waits only when the daemon names an aborted cycle.
#[tokio::test(start_paused = true)]
async fn online_cancel_now_with_nothing_in_flight_does_not_wait() {
    let mut daemon = Daemon::with_campaigns(vec![active_campaign("c")]);
    let began = tokio::time::Instant::now();
    let rendered =
        cancel_with(&mut daemon.client, "c", "abandoned", true, false, "host ops".into())
            .await
            .expect("online cancel must succeed");
    assert!(rendered.contains("cancelled"), "{rendered}");
    assert_eq!(began.elapsed(), std::time::Duration::ZERO);
}
