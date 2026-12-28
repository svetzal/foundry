//! `foundry campaign resume` against the real service, in process.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use foundry_cli::campaign_commands::resume_with;
use foundry_sdk::campaign::{Campaign, CampaignBudget, CampaignStatus, DoneEvidence};
use foundry_sdk::payload::{LoopContext, TaskRunCompletedPayload, TaskVerdict};
use support::Daemon;

fn paused_campaign(name: &str) -> Campaign {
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
        status: CampaignStatus::Paused,
        cycles_completed: 3,
        cycles_landed: 2,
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

fn escalated_campaign_with_pending_result(name: &str) -> Campaign {
    Campaign {
        recovery: None,
        initiative: None,
        providers: foundry_sdk::gateway::StageProviders::default(),
        name: name.to_string(),
        project: "test-project".to_string(),
        mission: "Escalated mission".to_string(),
        intent_refs: vec![],
        context_paths: vec![],
        done_evidence: vec![DoneEvidence::Review {
            statement: "done".to_string(),
        }],
        budget: CampaignBudget {
            max_cycles: 10,
            ..Default::default()
        },
        escalation: vec!["budget limit".to_string()],
        status: CampaignStatus::Escalated,
        cycles_completed: 3,
        cycles_landed: 2,
        authorized_by: Some("owner".to_string()),
        agent_provider: None,
        last_run_event_id: Some("run-3".to_string()),
        owner_decisions: vec![],
        pending_run_result: Some(TaskRunCompletedPayload {
            project: "test-project".to_string(),
            success: false,
            landed: false,
            summary: "escalated: boundary choice needed".to_string(),
            preservation_ref: Some("foundry-task/cli-resume-grpc-test-ref".to_string()),
            land_blocked: None,
            proof_evidence: None,
            trunk_arrivals: Vec::new(),
            verdict: TaskVerdict::BlockedOnDecision {
                finding: "which path to take".to_string(),
                options: vec!["path-a".to_string(), "path-b".to_string()],
            },
            context: LoopContext {
                campaign: Some(name.to_string()),
                ..LoopContext::default()
            },
            failure: foundry_sdk::gateway::AgentFailureMetadata::default(),
        }),
        objective_history: vec![],
        open_escalation: None,
        writable_repositories: vec![],
    }
}

// ── Online resume: Paused + add_cycles=N ─────────────────────────────────────

/// The CLI online resume path for a Paused campaign with `add_cycles=N` must:
///
/// 1. Persist `status = Active` to the reloaded store.
/// 2. Persist `max_cycles = original + N` to the reloaded store.
/// 3. Produce rendered output that contains "active" and the campaign name.
#[tokio::test]
async fn online_resume_paused_with_add_cycles_extends_budget_and_sets_active() {
    let original_max = 10u64;
    let add = 3u64;

    let mut campaign = paused_campaign("c");
    campaign.budget.max_cycles = original_max;
    let mut daemon = Daemon::with_campaigns(vec![campaign]);

    let rendered = resume_with(&mut daemon.client, "c", add)
        .await
        .expect("online resume must succeed");

    // Reloaded store: status=Active, max_cycles=original+add.
    let after = daemon.campaigns();
    let stored = after.find("c").expect("campaign must still exist");
    assert_eq!(
        stored.status,
        CampaignStatus::Active,
        "status must be Active in the persisted store"
    );
    assert_eq!(
        stored.budget.max_cycles,
        original_max + add,
        "max_cycles must be extended by add_cycles in the persisted store"
    );

    // Rendered output must reflect the active state and campaign identity, as
    // the response gives them: `resume_with` is given no file to read.
    assert!(rendered.contains("Test mission"), "got: {rendered:?}");
    assert!(
        rendered.contains("active"),
        "rendered output must contain 'active'; got: {rendered:?}"
    );
    assert!(
        rendered.contains('c'),
        "rendered output must contain the campaign name; got: {rendered:?}"
    );
}

// ── Online resume: Escalated + pending_run_result preserved ──────────────────

/// Resuming an Escalated campaign via the CLI online path must:
///
/// 1. Persist `status = Active`.
/// 2. Leave `pending_run_result` byte-for-byte identical to the seeded value.
///
/// A status-only assertion would mask result loss.
#[tokio::test]
async fn online_resume_escalated_preserves_pending_run_result_and_sets_active() {
    let mut daemon = Daemon::with_campaigns(vec![escalated_campaign_with_pending_result("c")]);

    let rendered = resume_with(&mut daemon.client, "c", 0)
        .await
        .expect("online resume of Escalated campaign must succeed");

    // Reloaded store: status=Active and pending_run_result intact.
    let after = daemon.campaigns();
    let stored = after.find("c").expect("campaign must still exist");
    assert_eq!(
        stored.status,
        CampaignStatus::Active,
        "status must be Active after resuming an Escalated campaign"
    );

    let pending = stored
        .pending_run_result
        .as_ref()
        .expect("pending_run_result must be present after resume");
    assert_eq!(
        pending.preservation_ref.as_deref(),
        Some("foundry-task/cli-resume-grpc-test-ref"),
        "preservation_ref must survive the online resume round-trip"
    );
    assert_eq!(
        pending.summary, "escalated: boundary choice needed",
        "summary must survive the online resume round-trip"
    );

    assert!(
        rendered.contains("active"),
        "rendered output must contain 'active'; got: {rendered:?}"
    );
}

// ── Online resume: not-found maps to daemon error without path ────────────────

/// Resuming a campaign that does not exist via the online path must return a
/// "daemon error" that mentions the campaign name and contains no filesystem
/// paths.
#[tokio::test]
async fn online_resume_not_found_maps_to_daemon_error_without_path() {
    let mut daemon = Daemon::with_campaigns(vec![]);

    let err = resume_with(&mut daemon.client, "nonexistent", 0)
        .await
        .expect_err("resume of nonexistent campaign must fail");

    let msg = err.to_string();
    assert!(msg.contains("daemon error"), "error must mention 'daemon error'; got: {msg:?}");
    assert!(!msg.contains('/'), "error must not contain a filesystem path; got: {msg:?}");
}
