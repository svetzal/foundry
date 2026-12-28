//! `foundry campaign decide` against the real service, in process.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use foundry_cli::campaign_commands::{decide, decide_with};
use foundry_sdk::campaign::{Campaign, CampaignBudget, CampaignStatus, DoneEvidence};
use support::{Daemon, NO_DAEMON, assert_unreachable_leaves_the_client_file_alone};

fn escalated_campaign(name: &str) -> Campaign {
    Campaign {
        recovery: None,
        initiative: None,
        providers: foundry_sdk::gateway::StageProviders::default(),
        name: name.to_string(),
        project: "test-project".to_string(),
        mission: "Need owner policy".to_string(),
        intent_refs: vec![],
        context_paths: vec![],
        done_evidence: vec![DoneEvidence::Review {
            statement: "done".to_string(),
        }],
        budget: CampaignBudget {
            max_cycles: 10,
            ..Default::default()
        },
        escalation: vec!["owner decision required".to_string()],
        status: CampaignStatus::Escalated,
        cycles_completed: 2,
        cycles_landed: 1,
        authorized_by: Some("owner".to_string()),
        agent_provider: None,
        last_run_event_id: Some("run-2".to_string()),
        owner_decisions: vec![],
        pending_run_result: None,
        objective_history: vec![],
        open_escalation: None,
        writable_repositories: vec![],
    }
}

#[tokio::test]
async fn online_decide_renders_owner_decision_from_rpc_response() {
    let mut daemon = Daemon::with_campaigns(vec![escalated_campaign("c")]);

    let rendered = decide_with(&mut daemon.client, "c", "Use the generated tonic client path.", 0)
        .await
        .expect("online decide must succeed");

    let stored = daemon.campaigns();
    let campaign = stored.find("c").expect("campaign");
    assert_eq!(campaign.status, CampaignStatus::Active);
    assert_eq!(campaign.owner_decisions.len(), 1);
    assert!(rendered.contains("Need owner policy"));
    assert!(rendered.contains("Owner decisions:"));
    assert!(rendered.contains("Use the generated tonic client path."));
    assert!(rendered.contains("owner"));
}

#[tokio::test]
async fn online_decide_not_found_maps_to_daemon_error() {
    let mut daemon = Daemon::with_campaigns(vec![]);

    let err = decide_with(&mut daemon.client, "missing", "Use the generated tonic client path.", 0)
        .await
        .expect_err("missing campaign must fail");

    let message = err.to_string();
    assert!(message.contains("daemon error"));
    assert!(message.contains("campaign 'missing' not found"));
}

#[tokio::test]
async fn online_decide_unreachable_daemon_leaves_store_byte_for_byte_unchanged() {
    assert_unreachable_leaves_the_client_file_alone(
        "foundry campaign decide c --offline",
        async |store| {
            decide(store, NO_DAEMON, false, "c", "Keep the generated client boundary.", 0).await
        },
    )
    .await;
}

/// An escalated campaign that has spent its budget, with a pending run result.
fn budget_exhausted_campaign(name: &str) -> Campaign {
    let mut campaign = escalated_campaign(name);
    campaign.cycles_completed = campaign.budget.max_cycles;
    campaign.pending_run_result = Some(foundry_sdk::payload::TaskRunCompletedPayload {
        project: "test-project".to_string(),
        success: true,
        landed: true,
        summary: "task completed, reviewed, and landed".to_string(),
        preservation_ref: Some("foundry-task/cli-decide-grpc-test-ref".to_string()),
        land_blocked: None,
        proof_evidence: None,
        trunk_arrivals: Vec::new(),
        verdict: foundry_sdk::payload::TaskVerdict::Complete,
        context: foundry_sdk::payload::LoopContext {
            campaign: Some(name.to_string()),
            ..foundry_sdk::payload::LoopContext::default()
        },
        failure: foundry_sdk::gateway::AgentFailureMetadata::default(),
    });
    campaign
}

fn store_bytes(daemon: &Daemon) -> Vec<u8> {
    foundry_sdk::files::read(daemon.path("campaigns.json")).expect("read store")
}

/// The stored `pending_run_result`, as the store file holds it.
fn pending_run_result_json(daemon: &Daemon) -> String {
    let raw: serde_json::Value = serde_json::from_slice(&store_bytes(daemon)).expect("parse");
    let pending = &raw["campaigns"][0]["pending_run_result"];
    assert!(!pending.is_null(), "the seeded campaign carries a pending run result");
    serde_json::to_string(pending).expect("serialize")
}

/// A budget-exhausted escalation answered with `decide --add-cycles 1` through
/// the generated client: the campaign is active with one more cycle, the
/// decision is recorded, and `pending_run_result` is untouched. A retry of the
/// same command lands on the now-active campaign and is refused as a repeat of
/// its latest decision, adding nothing, so owner-authorized cycles are never
/// spent twice.
#[tokio::test]
async fn online_decide_with_add_cycles_reactivates_a_budget_exhausted_campaign() {
    let mut daemon = Daemon::with_campaigns(vec![budget_exhausted_campaign("c")]);
    let pending_before = pending_run_result_json(&daemon);

    let rendered = decide_with(&mut daemon.client, "c", "Keep the current design.", 1)
        .await
        .expect("decide with add_cycles must succeed");

    let stored = daemon.campaigns();
    let campaign = stored.find("c").expect("campaign");
    assert_eq!(campaign.status, CampaignStatus::Active);
    assert_eq!(campaign.budget.max_cycles, 11, "the budget grows by exactly one");
    assert_eq!(campaign.owner_decisions.len(), 1);
    assert_eq!(campaign.owner_decisions[0].decision, "Keep the current design.");
    assert_eq!(
        pending_run_result_json(&daemon),
        pending_before,
        "pending_run_result must survive decide unchanged"
    );
    assert!(rendered.contains("10/11"), "rendered output shows the new budget: {rendered}");

    let retry = decide_with(&mut daemon.client, "c", "Keep the current design.", 1)
        .await
        .expect_err("a retried decide must be refused");
    assert!(
        retry.to_string().contains(
            "campaign 'c' already records this owner decision as its latest; nothing to apply"
        ),
        "{retry}"
    );
    let after_retry = daemon.campaigns();
    let campaign = after_retry.find("c").expect("campaign");
    assert_eq!(campaign.budget.max_cycles, 11, "a retry adds no cycles");
    assert_eq!(campaign.owner_decisions.len(), 1, "a retry records nothing");
}

/// Without `--add-cycles`, decide on a spent budget is refused, tells the owner
/// how to authorize more work, and leaves the store exactly as it was.
#[tokio::test]
async fn online_decide_on_a_spent_budget_without_add_cycles_is_refused() {
    let mut daemon = Daemon::with_campaigns(vec![budget_exhausted_campaign("c")]);
    let before = store_bytes(&daemon);

    let err = decide_with(&mut daemon.client, "c", "Keep the current design.", 0)
        .await
        .expect_err("decide on a spent budget without cycles must be refused");

    assert!(err.to_string().contains("add_cycles > 0"), "{err}");
    assert_eq!(
        store_bytes(&daemon),
        before,
        "a refused decide leaves the store byte-for-byte unchanged"
    );
}
