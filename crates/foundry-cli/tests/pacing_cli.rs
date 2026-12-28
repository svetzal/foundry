//! `foundry pacing` and the pacing owner controls on `foundry queue` (`hold`,
//! `release`) against the real service, in process, over an in-memory ledger
//! and in-memory pacing files.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::time::Duration;

use foundry_cli::daemon::unreachable_message;
use foundry_cli::origin::operator_origin;
use foundry_cli::pacing_commands::{
    drain, drain_with, lanes_for, pause, pause_with, resume, resume_with, show, show_offline,
    show_with,
};
use foundry_cli::queue_commands::{View, hold_or_release_with, list_with, show_with as show_item};
use foundry_sdk::event::{Event, EventType};
use foundry_sdk::pacing::{PacingPaths, PauseState};
use foundry_sdk::payload::work_item::WorkItemEventPayload;
use foundry_sdk::sentinel::SentinelStore;
use foundry_sdk::test_support::MemoryDir;
use foundry_sdk::throttle::Throttle;
use foundry_sdk::time::UtcDateTime;
use foundry_sdk::work_item::{
    WorkItem, WorkItemKind, WorkItemSpec, WorkItemState, WorkItemStore, WorkLane,
};
use support::{Daemon, NO_DAEMON, no_projects};

fn root(project: &str) -> Event {
    Event::new(
        EventType::ExecutionRequested,
        project.to_string(),
        Throttle::Full,
        serde_json::json!({"project": project, "workflow": "task", "prompt": "x"}),
    )
}

fn queued(id: &str, project: &str, reason: &str) -> WorkItem {
    let mut item = WorkItem::queued(
        WorkItemSpec {
            project: project.to_string(),
            objective: format!("objective for {id}"),
            kind: WorkItemKind::Task,
            lane: WorkLane::Interactive,
            origin: "foundry task".to_string(),
            trace_id: Some("a".repeat(32)),
        },
        root(project),
        UtcDateTime::now(),
    );
    item.id = id.to_string();
    item.reason = reason.to_string();
    item
}

fn running(id: &str, project: &str) -> WorkItem {
    let mut item = queued(id, project, "running");
    item.start(UtcDateTime::now());
    item
}

fn daemon_over(items: Vec<WorkItem>) -> Daemon {
    let home = MemoryDir::new();
    WorkItemStore { version: 1, items }
        .save(&home.path().join("work-items.json"))
        .expect("seed ledger");
    Daemon::over(home, no_projects(), SentinelStore::default_seed(), vec![])
}

fn pacing_paths(daemon: &Daemon) -> PacingPaths {
    PacingPaths {
        limits: daemon.path("pacing.json"),
        state: daemon.path("pacing-state.json"),
    }
}

fn paused(daemon: &Daemon) -> Vec<WorkLane> {
    PauseState::load(&daemon.path("pacing-state.json")).unwrap().paused
}

fn item_state(daemon: &Daemon, id: &str) -> WorkItemState {
    WorkItemStore::load(&daemon.path("work-items.json"))
        .unwrap()
        .find(id)
        .unwrap()
        .state
}

fn host() -> String {
    operator_origin(Some("test-host"), None)
}

// ── pacing show ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn pacing_show_prints_limits_running_waiting_and_paused_lanes_online_and_offline() {
    let mut daemon = daemon_over(vec![
        running("wi_run", "alpha"),
        queued("wi_wait", "alpha", "repository busy: wi_run"),
    ]);
    let pacing = pacing_paths(&daemon);
    foundry_sdk::files::write(&pacing.limits, r#"{"max_running": 3}"#).unwrap();
    let mut pauses = PauseState::default();
    pauses.pause(&[WorkLane::Campaign]);
    pauses.save(&pacing.state).unwrap();

    let online = show_with(&mut daemon.client, false).await.unwrap();
    let offline = show_offline(
        &daemon.path("work-items.json"),
        &pacing,
        &daemon.path("absent-registry.json"),
        false,
    )
    .unwrap();
    for (form, out) in [("online", online), ("offline", offline)] {
        assert!(out.contains("Limits: 1 of 3 running on this host"), "{form}:\n{out}");
        assert!(out.contains("Paused lanes: campaign"), "{form}:\n{out}");
        assert!(out.contains("wi_run") && out.contains("wi_wait"), "{form}:\n{out}");
        assert!(out.contains("repository busy: wi_run"), "{form}:\n{out}");
    }

    let json = show_with(&mut daemon.client, true).await.unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed["max_running"], 3);
    assert_eq!(parsed["running"], 1);
    assert_eq!(parsed["paused_lanes"], serde_json::json!(["campaign"]));
    assert_eq!(parsed["running_items"][0]["id"], "wi_run");
    assert_eq!(parsed["waiting_items"][0]["reason"], "repository busy: wi_run");
}

#[tokio::test]
async fn pacing_show_with_no_daemon_fails_and_names_the_offline_form() {
    let error = show(NO_DAEMON, false, false).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        unreachable_message(NO_DAEMON, Some("foundry pacing show --offline"))
    );
    // `queue hold` and `queue release` are in `queue_cli.rs`.
    for (command, refusal) in [
        ("pause", pause(NO_DAEMON, true, "all", None).await),
        ("resume", resume(NO_DAEMON, true, "all", None).await),
        ("drain", drain(NO_DAEMON, true, None, None).await),
    ] {
        let refusal = refusal.expect_err("a mutation must refuse --offline").to_string();
        assert!(refusal.contains("--offline is not supported"), "{command}: {refusal}");
    }
}

// ── pause and resume ──────────────────────────────────────────────────────────

#[tokio::test]
async fn pacing_pause_and_resume_change_the_persisted_lanes() {
    let mut daemon = daemon_over(vec![]);

    let out = pause_with(&mut daemon.client, lanes_for("campaign").unwrap(), host())
        .await
        .unwrap();
    assert_eq!(out, "paused; paused lanes: campaign\n");
    assert_eq!(paused(&daemon), vec![WorkLane::Campaign]);

    let out = pause_with(&mut daemon.client, lanes_for("all").unwrap(), host()).await.unwrap();
    assert_eq!(out, "paused; paused lanes: interactive, campaign, maintenance\n");

    let out = resume_with(&mut daemon.client, lanes_for("interactive").unwrap(), host())
        .await
        .unwrap();
    assert_eq!(out, "resumed; paused lanes: campaign, maintenance\n");

    let out = resume_with(&mut daemon.client, lanes_for("all").unwrap(), host())
        .await
        .unwrap();
    assert_eq!(out, "resumed; paused lanes: none\n");
    assert_eq!(paused(&daemon), vec![]);

    // The lane is checked before any daemon is asked, or the error would be
    // that none answers.
    let error = pause(NO_DAEMON, false, "nightly", None).await.unwrap_err();
    assert!(error.to_string().contains("--lane takes"), "{error}");
}

// ── drain ─────────────────────────────────────────────────────────────────────

#[tokio::test(start_paused = true)]
async fn pacing_drain_pauses_every_lane_and_exits_zero_when_nothing_runs() {
    let mut daemon = daemon_over(vec![queued("wi_wait", "alpha", "ready")]);

    let mut out = String::new();
    let idle = drain_with(&mut daemon.client, None, host(), &mut |text| out.push_str(text))
        .await
        .unwrap();

    assert!(idle, "got:\n{out}");
    assert!(out.contains("paused every lane; paused lanes: interactive, campaign, maintenance"));
    assert!(out.contains("idle: nothing is running"), "got:\n{out}");
    assert_eq!(
        paused(&daemon),
        WorkLane::ALL.to_vec(),
        "every lane stays paused: the quiet point holds until a resume"
    );
    assert_eq!(
        item_state(&daemon, "wi_wait"),
        WorkItemState::Queued,
        "waiting work is untouched"
    );
}

#[tokio::test(start_paused = true)]
async fn pacing_drain_with_a_timeout_exits_non_zero_naming_what_still_runs() {
    let mut daemon = daemon_over(vec![running("wi_run", "alpha")]);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);

    let mut out = String::new();
    let idle = drain_with(&mut daemon.client, Some(deadline), host(), &mut |text| {
        out.push_str(text);
    })
    .await
    .unwrap();

    assert!(!idle, "a running item past the timeout is a non-zero exit");
    assert!(out.contains("waiting for 1 running item(s) to settle"), "got:\n{out}");
    assert!(out.contains("still running after the timeout:"), "got:\n{out}");
    assert!(out.contains("wi_run  alpha  task"), "the item is named:\n{out}");
    assert_eq!(item_state(&daemon, "wi_run"), WorkItemState::Running, "untouched");
}

#[tokio::test(start_paused = true)]
async fn pacing_drain_prints_each_item_as_it_settles_then_exits_zero() {
    let mut daemon = daemon_over(vec![running("wi_run", "alpha")]);
    let ledger = daemon.path("work-items.json");
    let event_tx = daemon.ctx.event_tx.clone();

    // Settle once drain says it is waiting: it has subscribed, paused and seen
    // the item running, so the settlement must reach it as an event.
    let mut out = String::new();
    let idle = drain_with(&mut daemon.client, None, host(), &mut |text| {
        out.push_str(text);
        if !text.starts_with("waiting for 1 running item(s) to settle") {
            return;
        }
        let mut store = WorkItemStore::load(&ledger).unwrap();
        let item = store.find_mut("wi_run").unwrap();
        item.settle_cancelled("drained", None, UtcDateTime::now());
        let payload = Event::serialize_payload(&WorkItemEventPayload::from_item(item)).unwrap();
        let settled =
            Event::new(EventType::WorkItemSettled, item.project.clone(), Throttle::Full, payload);
        event_tx.send(settled).expect("drain is subscribed to Watch");
        store.save(&ledger).unwrap();
    })
    .await
    .unwrap();

    assert!(idle, "got:\n{out}");
    assert!(out.contains("settled wi_run: cancelled — drained"), "got:\n{out}");
    assert!(out.contains("idle: nothing is running"), "got:\n{out}");
}

// ── queue hold and release ────────────────────────────────────────────────────

#[tokio::test]
async fn queue_hold_and_release_move_an_item_out_of_and_back_into_the_queue() {
    let mut daemon = daemon_over(vec![queued("wi_q", "alpha", "ready")]);

    let out = hold_or_release_with(&mut daemon.client, "wi_q", host(), false).await.unwrap();
    assert_eq!(out, "wi_q: held — held by operator\n");
    assert_eq!(item_state(&daemon, "wi_q"), WorkItemState::Held);

    let out = list_with(&mut daemon.client, View::Overview, false, None, UtcDateTime::now())
        .await
        .unwrap();
    assert!(out.contains("held by operator"), "the row carries the reason:\n{out}");

    let out = hold_or_release_with(&mut daemon.client, "wi_q", host(), true).await.unwrap();
    assert_eq!(out, "wi_q: queued — ready\n");
    assert_eq!(item_state(&daemon, "wi_q"), WorkItemState::Queued);

    let error = hold_or_release_with(&mut daemon.client, "wi_q", host(), true)
        .await
        .expect_err("a queued item is not released")
        .to_string();
    assert!(error.contains("cannot be released from queued"), "got: {error}");

    let out = show_item(&mut daemon.client, "wi_q", false).await.unwrap();
    assert!(out.contains("work_item_held"), "the hold is in the item's events:\n{out}");
    assert!(out.contains("work_item_released"), "so is the release:\n{out}");
}
