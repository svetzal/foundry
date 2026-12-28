//! The daemon-authoritative `foundry campaign` commands against the real
//! service, in process, and their `--offline` forms on the client's files.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::path::Path;

use foundry_cli::campaign_commands::{
    ShowPaths, add, add_and_render, add_with, advance, advance_with, complete, complete_and_render,
    complete_with, decide, decide_and_render, decide_with, list, list_offline, list_with, pause,
    pause_and_render, pause_with, resume, resume_and_render, resume_with, show, show_offline,
    show_with,
};
use foundry_sdk::campaign::{
    Campaign, CampaignBudget, CampaignStatus, CampaignStore, DoneEvidence,
};
use foundry_sdk::event::{Event, EventType};
use foundry_sdk::registry::{ActionFlags, ProjectEntry, Registry, Stack};
use foundry_sdk::sentinel::SentinelStore;
use foundry_sdk::test_support::MemoryDir;
use foundry_sdk::throttle::Throttle;
use foundry_sdk::work_item::WorkItemStore;
use support::{
    Daemon, NO_DAEMON, assert_unreachable_leaves_the_client_file_alone, home_with_campaigns,
};

const DAEMON_ADD_MISSION: &str = "Daemon add mission marker";
const DAEMON_SHOW_MISSION: &str = "Daemon show mission marker";
const DAEMON_PAUSE_MISSION: &str = "Daemon pause mission marker";
const DAEMON_RESUME_MISSION: &str = "Daemon resume mission marker";
const DAEMON_DECIDE_MISSION: &str = "Daemon decide mission marker";
const DAEMON_COMPLETE_MISSION: &str = "Daemon complete mission marker";
const DAEMON_LIST_AGENT: &str = "daemon-list-agent";
const DAEMON_ADVANCE_REASON: &str = "campaign_advance_completed";
const OFFLINE_DECISION: &str = "Use the direct file recovery path.";
const OFFLINE_COMPLETION_REASON: &str = "Production evidence confirms the mission shipped.";

fn make_campaign(name: &str, status: CampaignStatus) -> Campaign {
    Campaign {
        recovery: None,
        initiative: None,
        providers: foundry_sdk::gateway::StageProviders::default(),
        name: name.to_string(),
        project: "daemon-project".to_string(),
        mission: format!("Mission for {name}"),
        intent_refs: vec![],
        context_paths: vec![],
        done_evidence: vec![DoneEvidence::Review {
            statement: "done".to_string(),
        }],
        budget: CampaignBudget {
            max_cycles: 8,
            ..Default::default()
        },
        escalation: vec![],
        status,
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

fn make_campaign_with_mission(
    name: &str,
    status: CampaignStatus,
    mission: &str,
    agent_provider: Option<&str>,
) -> Campaign {
    let mut campaign = make_campaign(name, status);
    campaign.mission = mission.to_string();
    campaign.agent_provider = agent_provider.map(ToOwned::to_owned);
    campaign
}

fn daemon_registry(repo_root: &Path) -> Registry {
    Registry {
        version: 2,
        projects: vec![ProjectEntry {
            name: "daemon-project".to_string(),
            path: repo_root.display().to_string(),
            stack: Stack::Rust,
            agent: "codex".to_string(),
            repo: "daemon/project".to_string(),
            branch: "main".to_string(),
            skip: None,
            actions: ActionFlags::default(),
            install: None,
            installs_skill: None,
            notes: None,
            timeout_secs: None,
            audit_exceptions: vec![],
            update_policy: None,
        }],
    }
}

fn definition(name: &str, mission: &str) -> String {
    serde_json::json!({
        "name": name,
        "project": "daemon-project",
        "mission": mission,
        "done_evidence": [{"kind": "review", "statement": "done"}],
        "authorized_by": "owner",
    })
    .to_string()
}

/// A daemon over [`daemon_campaigns_fixture`] whose registered project has a
/// checkout in memory.
fn daemon() -> Daemon {
    let home = home_with_campaigns(daemon_campaigns_fixture());
    let repo = home.path().join("repo");
    foundry_sdk::files::create_dir(&repo).unwrap();
    Daemon::over(home, daemon_registry(&repo), SentinelStore::default_seed(), vec![])
}

/// Stand in for a formation: complete the first advance requested, on its own
/// trace, which is what the command follows.
fn complete_the_next_advance(daemon: &Daemon) {
    let event_tx = daemon.ctx.event_tx.clone();
    let mut events = event_tx.subscribe();
    tokio::spawn(async move {
        while let Ok(event) = events.recv().await {
            if event.event_type != EventType::CampaignAdvanceRequested {
                continue;
            }
            let completed = Event::new(
                EventType::CampaignAdvanceCompleted,
                event.project.clone(),
                Throttle::Full,
                serde_json::json!({
                    "campaign": "advanceable",
                    "cycles_completed": 2,
                    "cycles_landed": 1,
                    "reason": DAEMON_ADVANCE_REASON
                }),
            )
            .with_trace_id(event.trace_id.clone());
            event_tx.send(completed).expect("the command is watching");
            break;
        }
    });
}

fn assert_daemon_mutations(daemon: &Daemon) {
    let store = daemon.campaigns();
    assert!(store.find("online-added").is_some());
    assert_eq!(store.find("pausable").expect("pausable").status, CampaignStatus::Paused);
    assert_eq!(store.find("resumable").expect("resumable").status, CampaignStatus::Active);
    let escalated = store.find("escalated").expect("escalated");
    assert_eq!(escalated.status, CampaignStatus::Active);
    assert_eq!(escalated.owner_decisions.len(), 1);
    assert_eq!(escalated.owner_decisions[0].decision, "Use the daemon path.");
    let completable = store.find("completable").expect("completable");
    assert_eq!(completable.status, CampaignStatus::Completed);
}

fn assert_offline_campaign_status(campaigns_path: &Path, campaign: &str, status: CampaignStatus) {
    assert_eq!(
        CampaignStore::load(campaigns_path)
            .expect("load offline campaigns")
            .find(campaign)
            .expect("campaign must exist")
            .status,
        status
    );
}

fn augment_offline_recovery_campaigns(campaigns_path: &Path) {
    let mut store = CampaignStore::load(campaigns_path).expect("load campaigns");
    store.campaigns.push(make_campaign("resume-offline", CampaignStatus::Paused));
    let mut decide = make_campaign("decide-offline", CampaignStatus::Escalated);
    decide.escalation.push("owner choice".to_string());
    store.campaigns.push(decide);
    let mut complete = make_campaign("complete-offline", CampaignStatus::Paused);
    complete.pending_run_result = Some(foundry_sdk::payload::TaskRunCompletedPayload {
        project: "daemon-project".to_string(),
        success: true,
        landed: true,
        summary: "done".to_string(),
        preservation_ref: None,
        land_blocked: None,
        proof_evidence: None,
        trunk_arrivals: Vec::new(),
        verdict: foundry_sdk::payload::TaskVerdict::Complete,
        context: foundry_sdk::payload::LoopContext {
            campaign: Some("complete-offline".to_string()),
            ..foundry_sdk::payload::LoopContext::default()
        },
        failure: foundry_sdk::gateway::AgentFailureMetadata::default(),
    });
    store.campaigns.push(complete);
    store.save(campaigns_path).expect("save augmented campaigns");
}

fn assert_offline_recovery_results(campaigns_path: &Path) {
    let saved = CampaignStore::load(campaigns_path).expect("load final campaigns");
    assert_eq!(
        saved.find("resume-offline").expect("resume-offline").status,
        CampaignStatus::Active
    );
    let decided = saved.find("decide-offline").expect("decide-offline");
    assert_eq!(decided.status, CampaignStatus::Active);
    assert_eq!(decided.owner_decisions.len(), 1);
    let completed = saved.find("complete-offline").expect("complete-offline");
    assert_eq!(completed.status, CampaignStatus::Completed);
    assert!(completed.pending_run_result.is_none());
}

fn daemon_campaigns_fixture() -> Vec<Campaign> {
    vec![
        make_campaign_with_mission(
            "showme",
            CampaignStatus::Active,
            DAEMON_SHOW_MISSION,
            Some(DAEMON_LIST_AGENT),
        ),
        make_campaign_with_mission(
            "pausable",
            CampaignStatus::Active,
            DAEMON_PAUSE_MISSION,
            Some("daemon-pause-agent"),
        ),
        make_campaign_with_mission(
            "resumable",
            CampaignStatus::Paused,
            DAEMON_RESUME_MISSION,
            Some("daemon-resume-agent"),
        ),
        make_campaign_with_mission(
            "escalated",
            CampaignStatus::Escalated,
            DAEMON_DECIDE_MISSION,
            Some("daemon-decide-agent"),
        ),
        make_campaign_with_mission(
            "completable",
            CampaignStatus::Paused,
            DAEMON_COMPLETE_MISSION,
            Some("daemon-complete-agent"),
        ),
        make_campaign_with_mission(
            "advanceable",
            CampaignStatus::Active,
            "daemon advance mission marker",
            Some("daemon-advance-agent"),
        ),
    ]
}

#[tokio::test(start_paused = true)]
async fn online_campaign_commands_render_daemon_owned_fields() {
    let mut daemon = daemon();
    let client = &mut daemon.client;

    let added = add_with(client, definition("online-added", DAEMON_ADD_MISSION)).await.unwrap();
    assert!(added.contains(DAEMON_ADD_MISSION), "{added}");
    let listed = list_with(client).await.unwrap();
    assert!(listed.contains(DAEMON_LIST_AGENT), "{listed}");
    let shown = show_with(client, "showme", false).await.unwrap();
    assert!(shown.contains(DAEMON_SHOW_MISSION), "{shown}");
    let paused = pause_with(client, "pausable").await.unwrap();
    assert!(paused.contains(DAEMON_PAUSE_MISSION), "{paused}");
    let resumed = resume_with(client, "resumable", 0).await.unwrap();
    assert!(resumed.contains(DAEMON_RESUME_MISSION), "{resumed}");
    let decided = decide_with(client, "escalated", "Use the daemon path.", 0).await.unwrap();
    assert!(decided.contains(DAEMON_DECIDE_MISSION), "{decided}");
    let completed = complete_with(client, "completable", OFFLINE_COMPLETION_REASON).await.unwrap();
    assert!(completed.contains(DAEMON_COMPLETE_MISSION), "{completed}");

    assert_daemon_mutations(&daemon);
}

#[tokio::test(start_paused = true)]
async fn online_campaign_advance_follows_its_own_trace_to_the_end() {
    let mut daemon = daemon();
    complete_the_next_advance(&daemon);

    let mut out = String::new();
    let origin = "host workbench: kicked off by hand".to_string();
    advance_with(&mut daemon.client, "advanceable", origin.clone(), &mut |text| {
        out.push_str(text);
    })
    .await
    .unwrap();

    assert!(out.starts_with("Event: evt_"), "{out}");
    assert!(out.contains(DAEMON_ADVANCE_REASON), "{out}");
    let ledger = WorkItemStore::load(&daemon.path("work-items.json")).unwrap();
    let root = ledger.items[0].pending_root.as_ref().expect("the advance waits in the queue");
    assert_eq!(root.payload["operator_origin"], origin, "the origin travels verbatim");
}

/// An advance already queued makes the next one a no-op that waits for nothing.
#[tokio::test(start_paused = true)]
async fn online_campaign_advance_reports_the_advance_already_in_flight() {
    let mut daemon = daemon();
    complete_the_next_advance(&daemon);
    let origin = || "host workbench".to_string();
    advance_with(&mut daemon.client, "advanceable", origin(), &mut |_| {})
        .await
        .unwrap();
    let ledger = WorkItemStore::load(&daemon.path("work-items.json")).unwrap();

    let mut out = String::new();
    advance_with(&mut daemon.client, "advanceable", origin(), &mut |text| out.push_str(text))
        .await
        .unwrap();

    assert!(out.contains(&ledger.items[0].id), "{out}");
    assert!(!out.contains("Event: "), "{out}");
    let after = WorkItemStore::load(&daemon.path("work-items.json")).unwrap();
    assert_eq!(after.items.len(), 1, "nothing was dispatched");
}

#[tokio::test]
async fn unreachable_online_campaign_commands_leave_the_client_file_alone() {
    let home = MemoryDir::new();
    let registry = home.path().join("registry.json");
    let file = home.path().join("online-added.json");
    foundry_sdk::files::write(&file, definition("online-added", DAEMON_ADD_MISSION)).unwrap();

    assert_unreachable_leaves_the_client_file_alone(
        "foundry campaign add <definition.json> --offline",
        async |store| add(store, &registry, NO_DAEMON, false, &file).await,
    )
    .await;
    assert_unreachable_leaves_the_client_file_alone(
        "foundry campaign list --offline",
        async |store| list(store, NO_DAEMON, false).await,
    )
    .await;
    assert_unreachable_leaves_the_client_file_alone(
        "foundry campaign show showme --offline",
        async |store| {
            let paths = ShowPaths {
                campaigns: store,
                work_items: &home.path().join("work-items.json"),
                events_dir: &home.path().join("events"),
            };
            show(paths, NO_DAEMON, false, "showme", false).await
        },
    )
    .await;
    assert_unreachable_leaves_the_client_file_alone(
        "foundry campaign pause pausable --offline",
        async |store| pause(store, NO_DAEMON, false, "pausable").await,
    )
    .await;
    assert_unreachable_leaves_the_client_file_alone(
        "foundry campaign resume resumable --offline",
        async |store| resume(store, NO_DAEMON, false, "resumable", 0).await,
    )
    .await;
    assert_unreachable_leaves_the_client_file_alone(
        "foundry campaign decide escalated --offline",
        async |store| decide(store, NO_DAEMON, false, "escalated", "Use the daemon path.", 0).await,
    )
    .await;
    assert_unreachable_leaves_the_client_file_alone(
        "foundry campaign complete completable --offline",
        async |store| {
            complete(store, NO_DAEMON, false, "completable", OFFLINE_COMPLETION_REASON).await
        },
    )
    .await;
    assert_unreachable_leaves_the_client_file_alone(
        "foundry campaign advance advanceable --offline",
        async |store| advance(NO_DAEMON, store, false, "advanceable", None).await,
    )
    .await;
}

#[tokio::test]
async fn offline_campaign_recovery_still_works() {
    let home = MemoryDir::new();
    let repo = home.path().join("repo");
    foundry_sdk::files::create_dir(&repo).unwrap();
    let registry = home.path().join("registry.json");
    daemon_registry(&repo).save(&registry).unwrap();
    let campaigns = home.path().join("campaigns.json");
    let work_items = home.path().join("work-items.json");
    let file = home.path().join("offline-added.json");
    foundry_sdk::files::write(&file, definition("offline-added", "Offline add mission marker"))
        .unwrap();

    add_and_render(&campaigns, &registry, NO_DAEMON, true, &file).await.unwrap();
    assert!(list_offline(&campaigns).unwrap().contains("offline-added"));
    let paths = ShowPaths {
        campaigns: &campaigns,
        work_items: &work_items,
        events_dir: &home.path().join("events"),
    };
    assert!(show_offline(paths, "offline-added", false).unwrap().contains("offline-added"));
    pause_and_render(&campaigns, NO_DAEMON, true, "offline-added").await.unwrap();
    assert_offline_campaign_status(&campaigns, "offline-added", CampaignStatus::Paused);

    augment_offline_recovery_campaigns(&campaigns);
    resume_and_render(&campaigns, NO_DAEMON, true, "resume-offline", 0)
        .await
        .unwrap();
    decide_and_render(&campaigns, NO_DAEMON, true, "decide-offline", OFFLINE_DECISION, 0)
        .await
        .unwrap();
    complete_and_render(
        &campaigns,
        &work_items,
        NO_DAEMON,
        true,
        "complete-offline",
        OFFLINE_COMPLETION_REASON,
    )
    .await
    .unwrap();

    assert_offline_recovery_results(&campaigns);
}

// ── escalation reason and owner options on `campaign show` ────────────────────

const LEGACY_REASON: &str = "campaign cycle budget exhausted (6)";

fn escalation_event(campaign: &str, reason: &str) -> Event {
    Event::new(
        EventType::CampaignEscalated,
        "daemon-project".to_string(),
        Throttle::Full,
        Event::serialize_payload(&foundry_sdk::payload::CampaignTerminalPayload {
            campaign: campaign.to_string(),
            project: "daemon-project".to_string(),
            reason: reason.to_string(),
            cycles_completed: 6,
            cycles_landed: 6,
        })
        .expect("payload serializes"),
    )
}

/// A campaign that escalated before Foundry kept the reason on the campaign:
/// `--offline` recovers it from the event log, as the daemon does, and writes
/// nothing back.
#[test]
fn offline_campaign_show_recovers_a_pre_record_escalation_from_the_event_log() {
    let home = home_with_campaigns(vec![make_campaign("legacy", CampaignStatus::Escalated)]);
    let campaigns = home.path().join("campaigns.json");
    let before = foundry_sdk::files::read(&campaigns).expect("read campaigns");
    let events_dir = home.path().join("events");
    foundry_engine::event_writer::EventWriter::new(events_dir.clone())
        .write(&escalation_event("legacy", LEGACY_REASON))
        .expect("write the logged escalation");
    let paths = ShowPaths {
        campaigns: &campaigns,
        work_items: &home.path().join("work-items.json"),
        events_dir: &events_dir,
    };

    let out = show_offline(paths, "legacy", false).unwrap();
    assert!(out.contains("Escalation:"), "{out}");
    assert!(out.contains(&format!("Reason:     {LEGACY_REASON}")), "{out}");
    assert!(out.contains("recovered from the event log"), "{out}");
    assert!(out.contains("Owner options:"), "{out}");
    for command in [
        "foundry campaign decide legacy --decision \"<text>\"",
        "foundry campaign resume legacy",
        "foundry campaign complete legacy --reason \"<text>\"",
        "foundry campaign cancel legacy --reason \"<text>\"",
    ] {
        assert!(out.contains(command), "missing `{command}` in:\n{out}");
    }

    let json = show_offline(paths, "legacy", true).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("--json output must parse");
    assert_eq!(parsed["status"], "escalated");
    assert_eq!(parsed["open_escalation"]["reason"], LEGACY_REASON);
    assert_eq!(parsed["open_escalation"]["from_event_log"], true);
    assert_eq!(
        parsed["owner_options"][0]["command"],
        "foundry campaign decide legacy --decision \"<text>\""
    );
    assert!(
        parsed["cycles"].as_array().expect("cycles array").is_empty(),
        "expected `parsed[\"cycles\"].as_array().expect(\"cycles array\")` to be empty: {:?}",
        parsed["cycles"].as_array().expect("cycles array")
    );

    assert_eq!(
        foundry_sdk::files::read(&campaigns).expect("read campaigns"),
        before,
        "a read writes nothing"
    );
}

#[tokio::test]
async fn online_campaign_show_prints_the_recorded_escalation_question_and_options() {
    let mut asking = make_campaign("asking", CampaignStatus::Escalated);
    asking.open_escalation = Some(foundry_sdk::campaign::CampaignEscalation {
        reason: "boundaries differ; options: A | B".to_string(),
        escalated_at: foundry_sdk::time::UtcDateTime::parse_from_rfc3339("2026-10-11T03:00:00Z")
            .expect("timestamp"),
        cycles_completed: 2,
        cycles_landed: 1,
        question: Some("boundaries differ".to_string()),
        choices: vec!["A".to_string(), "B".to_string()],
        from_event_log: false,
    });
    let active = make_campaign("steady", CampaignStatus::Active);
    let mut daemon = Daemon::with_campaigns(vec![asking, active]);

    let out = show_with(&mut daemon.client, "asking", false).await.unwrap();
    assert!(out.contains("Reason:     boundaries differ; options: A | B"), "{out}");
    assert!(
        out.contains("Escalated:  2026-10-11T03:00:00+00:00 at 2 cycles (1 landed)"),
        "{out}"
    );
    assert!(out.contains("Question:   boundaries differ"), "{out}");
    assert!(out.contains("Choice:     A") && out.contains("Choice:     B"), "{out}");
    assert!(!out.contains("recovered from the event log"), "{out}");
    assert!(out.contains("foundry campaign decide asking --decision \"<text>\""), "{out}");

    let json = show_with(&mut daemon.client, "asking", true).await.unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("--json output must parse");
    assert_eq!(parsed["open_escalation"]["question"], "boundaries differ");
    assert_eq!(parsed["open_escalation"]["choices"], serde_json::json!(["A", "B"]));
    assert!(parsed["open_escalation"].get("from_event_log").is_none());
    let commands: Vec<&str> = parsed["owner_options"]
        .as_array()
        .expect("owner_options array")
        .iter()
        .map(|o| o["command"].as_str().expect("command"))
        .collect();
    assert_eq!(commands.len(), 5, "{commands:?}");
    assert!(
        commands
            .contains(&"foundry campaign edit asking --done-evidence <file> --reason \"<text>\""),
        "an escalated campaign offers edit: {commands:?}"
    );

    let json = show_with(&mut daemon.client, "steady", true).await.unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("--json output must parse");
    assert!(parsed.get("open_escalation").is_none(), "an active campaign waits on nobody");
    let out = show_with(&mut daemon.client, "steady", false).await.unwrap();
    assert!(!out.contains("Escalation:"), "{out}");
}
