//! The daemon-authoritative observability commands against the real service,
//! in process.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use foundry_cli::daemon::unreachable_message;
use foundry_cli::event_commands::{
    emit_with, history, history_offline, history_with, status, status_with, trace, trace_with,
    watch_with,
};
use foundry_cli::proto::EmitRequest;
use foundry_sdk::event::{Event, EventType};
use foundry_sdk::sentinel::SentinelStore;
use foundry_sdk::test_support::MemoryDir;
use foundry_sdk::throttle::Throttle;
use foundry_sdk::time::UtcDateTime;
use foundry_sdk::trace::{BlockExecution, ProcessResult};
use foundryd::workflow_tracker::ActiveWorkflow;
use support::{Client, Daemon, NO_DAEMON, no_projects};

/// The day every trace here was recorded.
const DAY: &str = "2026-07-24";

fn parse_utc(timestamp: &str) -> UtcDateTime {
    UtcDateTime::parse_from_rfc3339(timestamp).expect("valid timestamp")
}

fn make_event(
    event_id: &str,
    event_type: EventType,
    project: &str,
    occurred_at: &str,
    trace_id: &str,
    span_id: &str,
) -> Event {
    let mut event =
        Event::new(event_type, project.to_string(), Throttle::Full, serde_json::json!({}));
    let occurred_at = parse_utc(occurred_at);
    event.id = event_id.to_string();
    event.occurred_at = occurred_at;
    event.recorded_at = occurred_at;
    event.trace_id = Some(trace_id.to_string());
    event.span_id = Some(span_id.to_string());
    event
}

struct BlockFixture<'a> {
    name: &'a str,
    trigger_event_id: &'a str,
    emitted_event_ids: &'a [&'a str],
    success: bool,
    duration_ms: u64,
    summary: &'a str,
    span_id: &'a str,
    parent_span_id: &'a str,
}

impl BlockFixture<'_> {
    fn build(self) -> BlockExecution {
        BlockExecution {
            block_name: self.name.to_string(),
            trigger_event_id: self.trigger_event_id.to_string(),
            success: self.success,
            summary: self.summary.to_string(),
            emitted_event_ids: self.emitted_event_ids.iter().map(|id| (*id).to_string()).collect(),
            duration_ms: self.duration_ms,
            raw_output: Some("daemon block output".to_string()),
            exit_code: Some(0),
            trigger_payload: serde_json::json!({"from":"test"}),
            emitted_payloads: vec![serde_json::json!({"ok": self.success})],
            audit_artifacts: vec![],
            span_id: Some(self.span_id.to_string()),
            parent_span_id: Some(self.parent_span_id.to_string()),
        }
    }
}

fn alpha_trace() -> ProcessResult {
    let root = make_event(
        "evt_alpha_root",
        EventType::ProjectRunStarted,
        "alpha",
        "2026-07-24T12:00:00Z",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "1111111111111111",
    );
    let completed = make_event(
        "evt_alpha_completed",
        EventType::ProjectRunCompleted,
        "alpha",
        "2026-07-24T12:00:05Z",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "1111111111111111",
    );
    ProcessResult {
        events: vec![root, completed],
        block_executions: vec![
            BlockFixture {
                name: "RunAlpha",
                trigger_event_id: "evt_alpha_root",
                emitted_event_ids: &["evt_alpha_completed"],
                success: true,
                duration_ms: 53,
                summary: "completed alpha",
                span_id: "2222222222222222",
                parent_span_id: "1111111111111111",
            }
            .build(),
        ],
        total_duration_ms: 53,
    }
}

fn alpha_failed_trace() -> ProcessResult {
    let root = make_event(
        "evt_alpha_failed",
        EventType::ProjectRunStarted,
        "alpha",
        "2026-07-24T09:00:00Z",
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        "3333333333333333",
    );
    ProcessResult {
        events: vec![root],
        block_executions: vec![
            BlockFixture {
                name: "RunAlphaFailed",
                trigger_event_id: "evt_alpha_failed",
                emitted_event_ids: &[],
                success: false,
                duration_ms: 19,
                summary: "failed alpha",
                span_id: "4444444444444444",
                parent_span_id: "3333333333333333",
            }
            .build(),
        ],
        total_duration_ms: 19,
    }
}

fn beta_trace() -> ProcessResult {
    let root = make_event(
        "evt_beta_root",
        EventType::ProjectRunStarted,
        "beta",
        "2026-07-24T10:30:00Z",
        "cccccccccccccccccccccccccccccccc",
        "5555555555555555",
    );
    ProcessResult {
        events: vec![root],
        block_executions: vec![
            BlockFixture {
                name: "RunBeta",
                trigger_event_id: "evt_beta_root",
                emitted_event_ids: &[],
                success: true,
                duration_ms: 31,
                summary: "completed beta",
                span_id: "6666666666666666",
                parent_span_id: "5555555555555555",
            }
            .build(),
        ],
        total_duration_ms: 31,
    }
}

fn traces() -> [(&'static str, ProcessResult); 3] {
    [
        ("evt_alpha_root", alpha_trace()),
        ("evt_alpha_failed", alpha_failed_trace()),
        ("evt_beta_root", beta_trace()),
    ]
}

/// A Foundry home whose `traces/` holds the three traces under [`DAY`].
fn home_with_traces() -> MemoryDir {
    let home = MemoryDir::new();
    let day = home.path().join("traces").join(DAY);
    foundry_sdk::files::create_dir_all(&day).unwrap();
    for (id, result) in traces() {
        let json = serde_json::to_string(&result).unwrap();
        foundry_sdk::files::write(day.join(format!("{id}.json")), json).unwrap();
    }
    home
}

/// A daemon that holds the three traces and runs a workflow on each project.
fn daemon() -> Daemon {
    let daemon =
        Daemon::over(home_with_traces(), no_projects(), SentinelStore::default_seed(), vec![]);
    for (id, result) in traces() {
        daemon.ctx.trace_store.insert(id.to_string(), result);
    }
    for (event_id, project, trace, started_at) in [
        ("wf_alpha", "alpha", "a", "2026-07-24T12:00:00Z"),
        ("wf_beta", "beta", "c", "2026-07-24T10:30:00Z"),
    ] {
        daemon.ctx.workflow_tracker.insert(ActiveWorkflow {
            event_id: event_id.to_string(),
            event_type: "project_run_started".to_string(),
            project: project.to_string(),
            trace_id: trace.repeat(32),
            started_at: parse_utc(started_at),
            campaign: None,
            initiative: None,
        });
    }
    daemon
}

fn assert_alpha_history(out: &str) {
    assert!(out.contains(DAY), "{out}");
    assert!(out.contains("evt_alpha_root"));
    assert!(out.contains("evt_alpha_failed"));
    assert!(out.contains("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
    assert!(out.contains("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"));
    assert!(out.contains("project_run_started"));
    assert!(out.contains("alpha"));
    assert!(out.contains("53ms"));
    assert!(out.contains("19ms"));
    assert!(!out.contains("evt_beta_root"));
    assert!(out.find("evt_alpha_root").unwrap() < out.find("evt_alpha_failed").unwrap());
}

#[tokio::test]
async fn online_history_reads_daemon_owned_filtered_history() {
    let mut daemon = daemon();
    let out = history_with(&mut daemon.client, Some(DAY), Some("alpha")).await.unwrap();
    assert_alpha_history(&out);
}

#[test]
fn offline_history_reads_the_traces_directory_it_is_given() {
    let home = home_with_traces();
    let dir = home.path().join("traces");
    let day: jiff::civil::Date = DAY.parse().unwrap();

    assert_alpha_history(&history_offline(&dir, Some(DAY), Some("alpha"), day));
    assert_alpha_history(&history_offline(
        &dir,
        None,
        Some("alpha"),
        day + jiff::Span::new().days(6),
    ));
    assert_eq!(
        history_offline(&dir, None, None, day + jiff::Span::new().days(7)),
        "No traces found in the last 7 days.\n"
    );
    assert_eq!(
        history_offline(&dir, Some("2026-07-23"), None, day),
        "No traces found for 2026-07-23.\n"
    );
}

#[tokio::test]
async fn online_trace_reads_daemon_owned_trace() {
    let mut daemon = daemon();
    let shown = trace_with(&mut daemon.client, "evt_alpha_root", false, false).await.unwrap();
    let out = shown.text;
    assert_eq!(shown.note, None);
    assert!(out.contains("[span] project_run_started  span=11111111…  parent=∅"));
    assert!(out.contains("project_run_started  project=alpha"));
    assert!(out.contains("project_run_completed  project=alpha"));
    assert!(out.contains("[block: RunAlpha]  block_span=22222222…  duration=53ms"));
    assert!(out.contains("Total: 53ms (blocks: 53ms)"));
}

#[tokio::test]
async fn a_trace_without_spans_is_rendered_flat_and_says_so() {
    let mut daemon = daemon();
    let mut legacy = alpha_trace();
    for event in &mut legacy.events {
        event.span_id = None;
    }
    daemon.ctx.trace_store.insert("evt_legacy".to_string(), legacy);

    let shown = trace_with(&mut daemon.client, "evt_legacy", false, false).await.unwrap();
    assert_eq!(shown.note, Some("(legacy trace: rendering flat)"));
    let asked = trace_with(&mut daemon.client, "evt_legacy", false, true).await.unwrap();
    assert_eq!(asked.note, None, "the operator asked for a flat trace");
    assert_eq!(shown.text, asked.text);
}

async fn status_of_span(client: &mut Client, span: &str) -> String {
    status_with(client, None, Some(span.to_string())).await.unwrap()
}

#[tokio::test]
async fn online_status_span_filter_uses_daemon_span_lookup() {
    let mut daemon = daemon();
    let out = status_of_span(&mut daemon.client, "1111111111111111").await;
    assert!(out.contains("wf_alpha [project_run_started] alpha"));
    assert!(!out.contains("wf_beta"));
    assert!(!out.contains("No active workflows"));
}

#[tokio::test]
async fn online_status_block_only_span_filters_to_owning_trace_only() {
    let mut daemon = daemon();
    let out = status_of_span(&mut daemon.client, "2222222222222222").await;
    assert!(out.contains("wf_alpha [project_run_started] alpha"));
    assert!(!out.contains("wf_beta"));
    assert!(!out.contains("No active workflows"));
}

#[tokio::test]
async fn online_status_unknown_span_keeps_existing_not_found_message() {
    let mut daemon = daemon();
    let out = status_of_span(&mut daemon.client, "ffffffffffffffff").await;
    assert_eq!(out, "No span found with id: ffffffffffffffff\n");
}

#[tokio::test]
async fn online_status_of_an_idle_daemon_says_nothing_is_active() {
    let mut daemon = Daemon::new(no_projects(), SentinelStore::default_seed());
    let out = status_with(&mut daemon.client, None, None).await.unwrap();
    assert_eq!(out, "No active workflows.\n");
}

#[tokio::test(start_paused = true)]
async fn a_waiting_emit_reports_the_event_and_then_its_trace() {
    let mut daemon = daemon();
    let request = EmitRequest {
        event_type: "greeting_requested".to_string(),
        project: "alpha".to_string(),
        ..EmitRequest::default()
    };
    let mut out = String::new();
    emit_with(&mut daemon.client, request, true, &mut |text| out.push_str(text))
        .await
        .unwrap();
    assert!(out.starts_with("Event emitted: evt_"), "{out}");
    assert!(out.contains("\nWaiting for processing to complete...\n"), "{out}");
    assert!(out.contains("greeting_requested"), "{out}");
    assert!(out.contains("\n---\nTotal: "), "{out}");
}

#[tokio::test(start_paused = true)]
async fn watch_reports_each_broadcast_event_as_it_arrives() {
    let mut daemon = daemon();
    let event_tx = daemon.ctx.event_tx.clone();
    let mut out = String::new();
    let mut report = |text: &str| out.push_str(text);

    // The clock is paused, so each wait ends only once every task is idle:
    // the watch is subscribed before the event is sent, and has reported it
    // before the watch is dropped.
    let send = async {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        event_tx.send(alpha_trace().events.remove(0)).expect("watch is subscribed");
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    };
    tokio::select! {
        ended = watch_with(&mut daemon.client, None, &mut report) => {
            panic!("the watch ended by itself: {ended:?}")
        }
        () = send => {}
    }
    assert!(out.contains("project_run_started"), "{out}");
}

#[tokio::test]
async fn unreachable_online_observability_commands_say_the_daemon_is_not_reachable() {
    let error = history(NO_DAEMON, false, Some(DAY), Some("alpha")).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        unreachable_message(
            NO_DAEMON,
            Some("foundry --offline history 2026-07-24 --project alpha")
        )
    );
    let error = status(NO_DAEMON, None, None).await.unwrap_err();
    assert_eq!(error.to_string(), unreachable_message(NO_DAEMON, None));
    let error = trace(NO_DAEMON, "evt_alpha_root", false, false).await.unwrap_err();
    assert_eq!(error.to_string(), unreachable_message(NO_DAEMON, None));
}
