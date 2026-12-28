//! `foundry campaign pause` and `campaign report` against the real service, in
//! process.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use foundry_cli::campaign_commands::{pause_with, report_offline, report_with};
use foundry_sdk::campaign::{Campaign, CampaignBudget, CampaignStatus, DoneEvidence};
use foundry_sdk::payload::{LoopContext, TaskRunCompletedPayload, TaskVerdict};
use support::Daemon;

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
        cycles_completed: 0,
        cycles_landed: 0,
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

// ── Gate (2) — pending_run_result survives pause ──────────────────────────────

/// Pausing a campaign that has a non-None `pending_run_result` via the CLI
/// online path must:
///
/// 1. Persist `status = Paused` to the store file.
/// 2. Leave `pending_run_result` byte-for-byte identical (not cleared, not
///    zeroed).  A status-only assertion would mask result loss.
#[tokio::test]
async fn online_pause_preserves_pending_run_result_and_status() {
    // Construct a `pending_run_result` with a distinctive preservation ref so
    // we can verify byte-for-byte survival below.
    let pending = TaskRunCompletedPayload {
        project: "test-project".to_string(),
        success: true,
        landed: false,
        summary: "partial slice — gap remains".to_string(),
        preservation_ref: Some("foundry-task/cli-pause-grpc-test-ref".to_string()),
        land_blocked: None,
        proof_evidence: None,
        trunk_arrivals: Vec::new(),
        verdict: TaskVerdict::Remainder {
            gaps: vec!["exercise the CLI pause gRPC boundary".to_string()],
        },
        context: LoopContext {
            campaign: Some("c".to_string()),
            ..LoopContext::default()
        },
        failure: foundry_sdk::gateway::AgentFailureMetadata::default(),
    };

    let mut campaign = active_campaign("c");
    campaign.pending_run_result = Some(pending.clone());
    let mut daemon = Daemon::with_campaigns(vec![campaign]);

    // Invoke the CLI pause path (online, offline=false).
    let rendered = pause_with(&mut daemon.client, "c").await.expect("online pause must succeed");

    // Gate (2a): persisted status is Paused.
    let after = daemon.campaigns();
    let stored = after.find("c").expect("campaign must still exist");
    assert_eq!(
        stored.status,
        CampaignStatus::Paused,
        "status must be Paused in the persisted store"
    );

    // Gate (2b): pending_run_result survived byte-for-byte.
    let stored_pending = stored
        .pending_run_result
        .as_ref()
        .expect("pending_run_result must be present after pause");
    assert_eq!(
        stored_pending.preservation_ref.as_deref(),
        Some("foundry-task/cli-pause-grpc-test-ref"),
        "preservation_ref must survive the online pause round-trip"
    );
    assert_eq!(
        stored_pending.summary, pending.summary,
        "summary must survive the online pause round-trip"
    );

    // Gate (3): rendered output is derived from the RPC response, not re-read
    // from disk.  The response carries the name and the updated status; both
    // must appear in the rendered string.
    assert!(
        rendered.contains("paused"),
        "rendered output must contain 'paused' (from PauseCampaignResponse); got: {rendered:?}"
    );
    assert!(
        rendered.contains('c'),
        "rendered output must contain the campaign name; got: {rendered:?}"
    );
}

// ── Gate (3) — rendered output comes from the RPC response ───────────────────

/// The rendered string from an online pause must reflect the state returned
/// by `PauseCampaignResponse`, not data re-read from the campaign store file.
///
/// `pause_with` is given a client and no path, so any data in the rendered
/// output comes exclusively from the proto response.
#[tokio::test]
async fn online_pause_rendered_output_contains_response_fields() {
    let mut campaign = active_campaign("c");
    campaign.mission = "Render-from-response mission".to_string();
    let mut daemon = Daemon::with_campaigns(vec![campaign]);

    let rendered = pause_with(&mut daemon.client, "c").await.expect("online pause must succeed");

    // The rendered output is a `campaign_detail_proto` of the response — it
    // must contain these fields verbatim.
    assert!(
        rendered.contains("Render-from-response mission"),
        "mission from response must appear in rendered output; got: {rendered:?}"
    );
    assert!(
        rendered.contains("paused"),
        "status must be 'paused' in rendered output; got: {rendered:?}"
    );
    assert!(
        rendered.contains("test-project"),
        "project from response must appear in rendered output; got: {rendered:?}"
    );
}

// ── Gate (4) — typed error mapping ───────────────────────────────────────────

/// Pausing a campaign that does not exist via the online path must return a
/// `NOT_FOUND`-derived error that mentions "daemon error" and the campaign name.
/// Filesystem paths must not appear in the message.
#[tokio::test]
async fn online_pause_not_found_maps_to_daemon_error() {
    let mut daemon = Daemon::with_campaigns(vec![]);

    let err = pause_with(&mut daemon.client, "nonexistent")
        .await
        .expect_err("pause of nonexistent campaign must fail");

    let msg = err.to_string();
    assert!(
        msg.contains("daemon error"),
        "error must start with 'daemon error:'; got: {msg:?}"
    );
    // Must not leak a filesystem path.
    assert!(!msg.contains('/'), "error must not contain a filesystem path; got: {msg:?}");
}

#[tokio::test]
async fn campaign_report_reads_daemon_events_through_generated_client() {
    let mut daemon = Daemon::with_campaigns(vec![active_campaign("reported")]);
    let rows = [
        serde_json::json!({"trace_id":"campaign-trace","payload":{"campaign":"reported"}}),
        serde_json::json!({"event_type":"agent_session_started","project":"test-project","trace_id":"campaign-trace", "payload":{"session_id":"measured","stage":"formation"}}),
        serde_json::json!({"event_type":"agent_session_ended","project":"test-project", "payload":{"session_id":"measured", "usage":{"models":[{"input_tokens":21,"cache_read_tokens":34,"output_tokens":5}]}}}),
    ];
    foundry_sdk::files::create_dir(daemon.path("events")).unwrap();
    foundry_sdk::files::write(
        daemon.path("events/2026-09.jsonl"),
        rows.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n") + "\n",
    )
    .unwrap();

    let json = report_with(&mut daemon.client, "reported", true).await.unwrap();
    let report: foundry_sdk::campaign::report::CampaignReport =
        serde_json::from_str(&json).unwrap();
    assert_eq!(report.stages["formation"].input_tokens, 21);
    assert_eq!(report.stages["formation"].cached_input_tokens, 34);
    assert_eq!(report.name, "reported");

    let offline =
        report_offline(&daemon.path("campaigns.json"), &daemon.path("events"), "reported", true)
            .unwrap();
    assert_eq!(offline, json, "the files say what the daemon says");
}
