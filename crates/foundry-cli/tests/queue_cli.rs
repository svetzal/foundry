//! Integration tests for `foundry queue` CLI behavior.
//!
//! These stand up a real `FoundryService` over tonic against a temporary
//! work-item ledger, so the online path is exercised end to end through the
//! `ListWorkItems` / `GetWorkItem` / `ListWorkItemEvents` RPCs rather than
//! against a stub. The daemon's events directory is written by the real
//! `EventWriter`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::process::Command;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use foundry_blocks::trace_writer::TraceWriter;
use foundry_engine::engine::Engine;
use foundry_engine::event_writer::EventWriter;
use foundry_sdk::campaign::{Campaign, CampaignStatus, CampaignStore};
use foundry_sdk::event::{Event, EventType};
use foundry_sdk::payload::WorkItemEventPayload;
use foundry_sdk::registry::Registry;
use foundry_sdk::sentinel::SentinelStore;
use foundry_sdk::throttle::Throttle;
use foundry_sdk::time::UtcDateTime;
use foundry_sdk::work_item::{
    WorkDisposition, WorkItem, WorkItemKind, WorkItemSpec, WorkItemState, WorkItemStore, WorkLane,
};
use foundryd::{
    service::{FoundryService, RuntimeContext, StoreConfig},
    trace_store::TraceStore,
    workflow_tracker::WorkflowTracker,
};
use tempfile::{NamedTempFile, TempDir};
use tokio::sync::{Notify, broadcast};
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::Server;

/// A port nothing listens on, so the online path must fail rather than connect.
const DUMMY_ADDR: &str = "http://127.0.0.1:9";

fn at(seconds: i64) -> UtcDateTime {
    UtcDateTime::from_timestamp(seconds, 0).expect("in-range timestamp")
}

fn item(
    id: &str,
    project: &str,
    kind: WorkItemKind,
    lane: WorkLane,
    state: WorkItemState,
    settled: i64,
) -> WorkItem {
    let mut item = WorkItem::submitted(
        WorkItemSpec {
            project: project.to_string(),
            objective: format!("objective for {id}"),
            kind,
            lane,
            origin: "integration-test".to_string(),
            trace_id: Some("a".repeat(32)),
        },
        at(1_000),
    );
    item.id = id.to_string();
    item.state = state;
    item.reason = format!("reason for {id}");
    item.started_at = Some(at(1_001));
    if !matches!(state, WorkItemState::Running | WorkItemState::Submitted | WorkItemState::Queued) {
        item.settled_at = Some(at(settled));
    }
    item
}

/// One item in every state across two projects, with the preserved item
/// carrying a full settlement record.
fn seeded_ledger() -> WorkItemStore {
    let mut preserved = item(
        "wi_preserved",
        "beta",
        WorkItemKind::MajorUpgrade,
        WorkLane::Maintenance,
        WorkItemState::Preserved,
        5_000,
    );
    preserved.disposition = Some(WorkDisposition {
        task_branch: None,
        branch_cleanup: Vec::new(),
        verdict: "remainder".to_string().into(),
        landed_commit: None,
        preservation_ref: Some("foundry/majors/serde".to_string()),
        worktree: Some("/tmp/worktrees/beta".to_string()),
        worktree_removed: Some(false),
    });

    WorkItemStore {
        version: 1,
        items: vec![
            item(
                "wi_running",
                "alpha",
                WorkItemKind::Task,
                WorkLane::Interactive,
                WorkItemState::Running,
                0,
            ),
            item(
                "wi_submitted",
                "alpha",
                WorkItemKind::CampaignCycle,
                WorkLane::Campaign,
                WorkItemState::Submitted,
                0,
            ),
            item(
                "wi_queued",
                "beta",
                WorkItemKind::Maintenance,
                WorkLane::Maintenance,
                WorkItemState::Queued,
                0,
            ),
            preserved,
            item(
                "wi_needs",
                "alpha",
                WorkItemKind::Task,
                WorkLane::Interactive,
                WorkItemState::NeedsDecision,
                4_000,
            ),
            item(
                "wi_failed",
                "beta",
                WorkItemKind::Remediation,
                WorkLane::Maintenance,
                WorkItemState::Failed,
                3_000,
            ),
            item(
                "wi_landed",
                "alpha",
                WorkItemKind::Release,
                WorkLane::Maintenance,
                WorkItemState::Landed,
                6_000,
            ),
            item(
                "wi_cancelled",
                "beta",
                WorkItemKind::Task,
                WorkLane::Interactive,
                WorkItemState::Cancelled,
                2_000,
            ),
        ],
    }
}

/// Build a service over `work_items_path`, keeping its trace files and its
/// events directory (`state_dir/events`) under `state_dir`.
fn make_service(
    work_items_path: std::path::PathBuf,
    state_dir: &std::path::Path,
) -> FoundryService {
    make_service_with_registry(
        work_items_path,
        state_dir,
        Registry {
            version: 2,
            projects: vec![],
        },
    )
}

fn make_service_with_registry(
    work_items_path: std::path::PathBuf,
    state_dir: &std::path::Path,
    registry: Registry,
) -> FoundryService {
    make_service_with_campaigns(work_items_path, state_dir, registry, std::path::PathBuf::new())
}

fn make_service_with_campaigns(
    work_items_path: std::path::PathBuf,
    state_dir: &std::path::Path,
    registry: Registry,
    campaigns_path: std::path::PathBuf,
) -> FoundryService {
    let (event_tx, _rx) = broadcast::channel(64);
    let registry = Arc::new(RwLock::new(registry));
    let mut engine = Engine::new();
    engine.register(Box::new(foundry_blocks::blocks::ReconcileWork::new(
        registry.clone(),
        work_items_path.clone(),
        state_dir.join("worktrees"),
        state_dir.join("events"),
        state_dir.join("reconcile"),
    )));
    let engine = Arc::new(
        engine
            .with_event_broadcaster(event_tx.clone())
            .with_event_writer(Arc::new(EventWriter::new(state_dir.join("events")))),
    );
    let traces = state_dir.join("traces");
    let trace_writer =
        Arc::new(TraceWriter::new(traces.to_str().expect("trace dir must be UTF-8")));
    let trace_store = Arc::new(TraceStore::with_trace_writer(
        Duration::from_secs(60),
        Arc::clone(&trace_writer),
    ));
    let workflow_tracker = Arc::new(WorkflowTracker::new());

    let ctx = RuntimeContext {
        engine,
        trace_store,
        workflow_tracker,
        trace_writer,
        event_tx,
        registry,
    };
    let stores = StoreConfig {
        work_items_path,
        events_dir: state_dir.join("events"),
        campaigns_path,
        registry_path: std::path::PathBuf::new(),
        sentinels: Arc::new(RwLock::new(SentinelStore {
            version: 1,
            sentinels: vec![],
        })),
        sentinels_path: std::path::PathBuf::new(),
        scheduler_reload: Arc::new(Notify::new()),
    };

    FoundryService::new(ctx, stores)
}

async fn start_server(service: FoundryService) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind ephemeral port");
    let port = listener.local_addr().expect("local addr").port();
    let incoming = TcpListenerStream::new(listener);

    tokio::spawn(async move {
        Server::builder()
            .add_service(service.into_server())
            .serve_with_incoming(incoming)
            .await
            .expect("gRPC server error");
    });
    tokio::task::yield_now().await;

    format!("http://127.0.0.1:{port}")
}

/// One `work_item_*` event for the seeded item `id`, as it stood in `state`.
fn lifecycle_event(id: &str, event_type: EventType, state: WorkItemState, second: i64) -> Event {
    let subject = seeded_ledger()
        .items
        .into_iter()
        .find(|item| item.id == id)
        .expect("the id is seeded");
    let mut snapshot = subject.clone();
    snapshot.state = state;
    snapshot.reason = format!("{} for {id}", state.tag());
    let mut event = Event::new(
        event_type,
        subject.project.clone(),
        Throttle::Full,
        Event::serialize_payload(&WorkItemEventPayload::from_item(&snapshot))
            .expect("payload serializes"),
    );
    // A fixed id, so every call describes the very same logged event.
    event.id = format!("evt_{id}_{}", event.event_type.as_str());
    event.occurred_at = at(second);
    event.recorded_at = at(second);
    event.trace_id = subject.trace_id;
    event
}

/// The seeded `work_item_*` events, in the order the log is written. Every
/// seeded item shares one trace, so only the payload item id tells them apart.
fn seeded_events() -> Vec<Event> {
    vec![
        lifecycle_event(
            "wi_preserved",
            EventType::WorkItemSettled,
            WorkItemState::Preserved,
            5_000,
        ),
        lifecycle_event("wi_running", EventType::WorkItemStarted, WorkItemState::Running, 1_001),
        lifecycle_event(
            "wi_preserved",
            EventType::WorkItemSubmitted,
            WorkItemState::Submitted,
            1_000,
        ),
        lifecycle_event("wi_preserved", EventType::WorkItemStarted, WorkItemState::Running, 1_002),
    ]
}

/// The seeded events of `wi_preserved`, in chronological order.
fn preserved_events_in_order() -> Vec<Event> {
    let events = seeded_events();
    vec![events[2].clone(), events[3].clone(), events[0].clone()]
}

/// Write `events` into `events_dir` through the real `EventWriter`.
fn write_events(events_dir: &std::path::Path, events: &[Event]) {
    let writer = EventWriter::new(events_dir);
    for event in events {
        writer.write(event).expect("EventWriter writes the event");
    }
}

/// Stand up a daemon over a ledger seeded with one item in every state and an
/// events directory holding the seeded `work_item_*` events.
async fn daemon_over_seeded_ledger() -> (String, NamedTempFile, TempDir) {
    let ledger = NamedTempFile::new().expect("tempfile for the daemon ledger");
    seeded_ledger().save(ledger.path()).expect("seed the daemon ledger");
    let state = tempfile::tempdir().expect("tempdir for daemon state");
    write_events(&state.path().join("events"), &seeded_events());
    let service = make_service(ledger.path().to_path_buf(), state.path());
    let addr = start_server(service).await;
    (addr, ledger, state)
}

fn run_foundry(
    home: &std::path::Path,
    work_items_path: &std::path::Path,
    addr: &str,
    args: &[&str],
) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_foundry"))
        .arg("--addr")
        .arg(addr)
        .args(args)
        .env("HOME", home)
        .env_remove("FOUNDRY_HOME")
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("FOUNDRY_WORK_ITEMS_PATH", work_items_path)
        .env("FOUNDRY_CAMPAIGNS_PATH", client_campaigns_path(home))
        .output()
        .expect("run foundry binary")
}

/// Run the CLI with an explicit client-side events directory.
fn run_foundry_with_events(
    home: &std::path::Path,
    work_items_path: &std::path::Path,
    events_dir: &std::path::Path,
    addr: &str,
    args: &[&str],
) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_foundry"))
        .arg("--addr")
        .arg(addr)
        .args(args)
        .env("HOME", home)
        .env_remove("FOUNDRY_HOME")
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("FOUNDRY_WORK_ITEMS_PATH", work_items_path)
        .env("FOUNDRY_EVENTS_DIR", events_dir)
        .env("FOUNDRY_CAMPAIGNS_PATH", client_campaigns_path(home))
        .output()
        .expect("run foundry binary")
}

/// The client-side campaign store `--offline` reads, inside the client home.
fn client_campaigns_path(home: &std::path::Path) -> std::path::PathBuf {
    home.join(".foundry/campaigns.json")
}

/// The `Events:` block of `queue show` output: every line after the heading.
fn event_lines(out: &str) -> Vec<String> {
    let start = out
        .find("\nEvents:\n")
        .unwrap_or_else(|| panic!("no Events heading in:\n{out}"));
    out[start + "\nEvents:\n".len()..].lines().map(ToString::to_string).collect()
}

/// Assert each line carries the matching event's id and type, in order.
fn assert_event_lines(out: &str, expected: &[Event]) {
    let lines = event_lines(out);
    assert_eq!(lines.len(), expected.len(), "one line per event in:\n{out}");
    for (line, event) in lines.iter().zip(expected) {
        assert!(line.contains(&event.id), "'{}' missing from '{line}'", event.id);
        assert!(line.contains(&event.event_type.as_str()), "type missing from '{line}'");
    }
}

/// The `(id, event_type)` pairs of a `--json` `events` array, in order.
fn json_event_ids_and_types(parsed: &serde_json::Value) -> Vec<(String, String)> {
    parsed["events"]
        .as_array()
        .expect("an events array")
        .iter()
        .map(|event| {
            (
                event["id"].as_str().expect("id").to_string(),
                event["event_type"].as_str().expect("event_type").to_string(),
            )
        })
        .collect()
}

fn ids_and_types(events: &[Event]) -> Vec<(String, String)> {
    events
        .iter()
        .map(|event| (event.id.clone(), event.event_type.as_str()))
        .collect()
}

fn stdout_string(output: &std::process::Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("stdout must be valid UTF-8")
}

fn stderr_string(output: &std::process::Output) -> String {
    String::from_utf8(output.stderr.clone()).expect("stderr must be valid UTF-8")
}

fn assert_command_succeeded(output: &std::process::Output) {
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        stdout_string(output),
        stderr_string(output)
    );
}

/// The block of output under `heading`, up to the next blank line.
fn section_after(out: &str, heading: &str) -> String {
    let start = out
        .find(heading)
        .unwrap_or_else(|| panic!("heading '{heading}' missing from:\n{out}"));
    let rest = &out[start + heading.len()..];
    let end = rest.find("\n\n").unwrap_or(rest.len());
    rest[..end].to_string()
}

fn assert_ids_under(out: &str, heading: &str, expected: &[&str]) {
    let section = section_after(out, heading);
    for id in expected {
        assert!(section.contains(id), "'{id}' missing under '{heading}' in:\n{out}");
    }
}

/// The client-side ledger path the online path must never touch.
fn client_ledger_path(home: &std::path::Path) -> std::path::PathBuf {
    home.join(".foundry/work-items.json")
}

fn seed_client_ledger_trap(home: &std::path::Path) -> (std::path::PathBuf, Vec<u8>) {
    let path = client_ledger_path(home);
    std::fs::create_dir_all(path.parent().expect("client ledger path must have a parent"))
        .expect("create client ledger parent");
    let bytes = br"not valid json and must stay untouched".to_vec();
    std::fs::write(&path, &bytes).expect("seed client ledger trap bytes");
    (path, bytes)
}

// ── online reads ──────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn online_queue_prints_every_seeded_id_under_the_correct_group_heading() {
    let (addr, ledger, _traces) = daemon_over_seeded_ledger().await;
    let home = tempfile::tempdir().expect("client home");

    let output = run_foundry(home.path(), ledger.path(), &addr, &["queue"]);
    assert_command_succeeded(&output);
    let out = stdout_string(&output);

    assert_ids_under(&out, "Running", &["wi_running"]);
    assert_ids_under(&out, "Queued", &["wi_submitted", "wi_queued"]);
    assert_ids_under(&out, "Foundry is on it", &["wi_preserved", "wi_needs", "wi_failed"]);
    assert_ids_under(&out, "Settled (last 20)", &["wi_landed", "wi_cancelled"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn online_queue_json_parses_and_carries_the_same_ids_and_states() {
    let (addr, ledger, _traces) = daemon_over_seeded_ledger().await;
    let home = tempfile::tempdir().expect("client home");

    let output = run_foundry(home.path(), ledger.path(), &addr, &["queue", "--json"]);
    assert_command_succeeded(&output);

    let parsed: serde_json::Value =
        serde_json::from_str(&stdout_string(&output)).expect("--json output must parse");
    let array = parsed["items"].as_array().expect("an items array");
    assert_eq!(
        parsed["escalated_campaigns"],
        serde_json::json!([]),
        "no campaign store, no escalated campaigns"
    );

    let mut seen: Vec<(String, String)> = array
        .iter()
        .map(|item| {
            (
                item["id"].as_str().expect("id is a string").to_string(),
                item["state"].as_str().expect("state is a string").to_string(),
            )
        })
        .collect();
    seen.sort();

    let mut expected: Vec<(String, String)> = seeded_ledger()
        .items
        .iter()
        .map(|item| (item.id.clone(), item.state.tag().to_string()))
        .collect();
    expected.sort();

    assert_eq!(seen, expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn online_queue_show_prints_the_items_record_and_settlement_fields() {
    let (addr, ledger, _traces) = daemon_over_seeded_ledger().await;
    let home = tempfile::tempdir().expect("client home");

    let output = run_foundry(home.path(), ledger.path(), &addr, &["queue", "show", "wi_preserved"]);
    assert_command_succeeded(&output);
    let out = stdout_string(&output);

    for expected in [
        "wi_preserved",
        "beta",
        "major_upgrade",
        "maintenance",
        "preserved",
        "reason for wi_preserved",
        "remainder",
        "foundry/majors/serde",
        "/tmp/worktrees/beta",
        "Worktree removed: no",
    ] {
        assert!(out.contains(expected), "'{expected}' missing from:\n{out}");
    }
    assert!(!out.contains("Landed commit:"), "an unrecorded field must stay absent:\n{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn online_queue_show_of_an_unsettled_item_omits_every_settlement_field() {
    let (addr, ledger, _traces) = daemon_over_seeded_ledger().await;
    let home = tempfile::tempdir().expect("client home");

    let output = run_foundry(home.path(), ledger.path(), &addr, &["queue", "show", "wi_running"]);
    assert_command_succeeded(&output);
    let out = stdout_string(&output);

    for absent in [
        "Settled:",
        "Verdict:",
        "Landed commit:",
        "Worktree removed:",
    ] {
        assert!(!out.contains(absent), "'{absent}' must be absent from:\n{out}");
    }
    assert!(!out.contains("false"), "no optional may render as 'false':\n{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn online_queue_show_json_carries_the_settlement_fields_for_one_id() {
    let (addr, ledger, _traces) = daemon_over_seeded_ledger().await;
    let home = tempfile::tempdir().expect("client home");

    let output = run_foundry(
        home.path(),
        ledger.path(),
        &addr,
        &["queue", "show", "wi_preserved", "--json"],
    );
    assert_command_succeeded(&output);

    let parsed: serde_json::Value =
        serde_json::from_str(&stdout_string(&output)).expect("--json output must parse");
    assert_eq!(parsed["id"], serde_json::json!("wi_preserved"));
    assert_eq!(parsed["state"], serde_json::json!("preserved"));
    assert_eq!(parsed["verdict"], serde_json::json!("remainder"));
    assert_eq!(parsed["worktree_removed"], serde_json::json!(false));
    assert!(
        parsed.as_object().expect("object").get("landed_commit").is_none(),
        "an unrecorded field must stay absent: {parsed}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn online_queue_show_of_a_missing_id_fails_with_a_not_found_message() {
    let (addr, ledger, _traces) = daemon_over_seeded_ledger().await;
    let home = tempfile::tempdir().expect("client home");

    let output = run_foundry(home.path(), ledger.path(), &addr, &["queue", "show", "wi_missing"]);

    assert!(!output.status.success(), "an unknown id must exit non-zero");
    let err = stderr_string(&output);
    assert!(err.contains("wi_missing"), "stderr should name the id: {err}");
    assert!(err.contains("not found"), "stderr should say not found: {err}");
    assert!(stdout_string(&output).is_empty(), "no record may be printed for a missing id");
}

#[tokio::test(flavor = "multi_thread")]
async fn online_queue_open_omits_running_and_landed_ids() {
    let (addr, ledger, _traces) = daemon_over_seeded_ledger().await;
    let home = tempfile::tempdir().expect("client home");

    let output = run_foundry(home.path(), ledger.path(), &addr, &["queue", "open"]);
    assert_command_succeeded(&output);
    let out = stdout_string(&output);

    for present in ["wi_preserved", "wi_needs", "wi_failed"] {
        assert!(out.contains(present), "'{present}' must appear in:\n{out}");
    }
    for absent in [
        "wi_running",
        "wi_submitted",
        "wi_queued",
        "wi_landed",
        "wi_cancelled",
    ] {
        assert!(!out.contains(absent), "'{absent}' must not appear in:\n{out}");
    }
}

/// Open items whose `ListWorkItems` response is about 6 MiB, over tonic's
/// default 4 MiB decode limit, like the 3,973-item ledger on mojility-ops-01.
const LARGE_LEDGER_ITEMS: usize = 48;

fn large_ledger() -> WorkItemStore {
    let reason = "r".repeat(128 * 1024);
    WorkItemStore {
        items: (0..LARGE_LEDGER_ITEMS)
            .map(|n| {
                let mut item = item(
                    &format!("wi_large_{n:03}"),
                    "alpha",
                    WorkItemKind::Maintenance,
                    WorkLane::Maintenance,
                    WorkItemState::Failed,
                    2_000 + i64::try_from(n).expect("small index"),
                );
                item.reason.clone_from(&reason);
                item
            })
            .collect(),
        ..WorkItemStore::default()
    }
}

async fn daemon_over_large_ledger() -> (String, NamedTempFile, TempDir) {
    let ledger = NamedTempFile::new().expect("tempfile for the daemon ledger");
    large_ledger().save(ledger.path()).expect("seed the daemon ledger");
    let state = tempfile::tempdir().expect("tempdir for daemon state");
    let service = make_service(ledger.path().to_path_buf(), state.path());
    let addr = start_server(service).await;
    (addr, ledger, state)
}

#[tokio::test(flavor = "multi_thread")]
async fn online_queue_open_reads_a_ledger_over_tonics_default_message_limit() {
    let (addr, ledger, _state) = daemon_over_large_ledger().await;
    let home = tempfile::tempdir().expect("client home");

    let output = run_foundry(home.path(), ledger.path(), &addr, &["queue", "open", "--json"]);
    assert_command_succeeded(&output);
    let stdout = stdout_string(&output);
    assert!(stdout.len() > 4 * 1024 * 1024, "the response must exceed 4 MiB");

    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).expect("--json output must parse");
    let items = parsed["items"].as_array().expect("an items array");
    assert_eq!(items.len(), LARGE_LEDGER_ITEMS);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lower_client_message_limit_refuses_the_response_and_names_the_variable() {
    let (addr, ledger, _state) = daemon_over_large_ledger().await;
    let home = tempfile::tempdir().expect("client home");

    let output = Command::new(env!("CARGO_BIN_EXE_foundry"))
        .args(["--addr", &addr, "queue", "open"])
        .env("HOME", home.path())
        .env_remove("FOUNDRY_HOME")
        .env("XDG_CONFIG_HOME", home.path().join(".config"))
        .env("FOUNDRY_WORK_ITEMS_PATH", ledger.path())
        .env("FOUNDRY_CAMPAIGNS_PATH", client_campaigns_path(home.path()))
        .env("FOUNDRY_GRPC_MAX_MESSAGE_MIB", "1")
        .output()
        .expect("run foundry binary");

    assert!(!output.status.success(), "a 1 MiB limit must refuse a 6 MiB response");
    let stderr = stderr_string(&output);
    assert!(stderr.contains("message length too large"), "{stderr}");
    assert!(stderr.contains("FOUNDRY_GRPC_MAX_MESSAGE_MIB"), "{stderr}");
}

#[tokio::test(flavor = "multi_thread")]
async fn online_reads_never_create_the_client_side_ledger() {
    // The daemon's own ledger is held only to keep the temp file alive; the
    // point of this test is the client-side path, which is passed instead.
    let (addr, _ledger, _traces) = daemon_over_seeded_ledger().await;
    let home = tempfile::tempdir().expect("client home");
    let client = client_ledger_path(home.path());

    for args in [
        vec!["queue"],
        vec!["queue", "open"],
        vec!["queue", "show", "wi_running"],
    ] {
        let output = run_foundry(home.path(), &client, &addr, &args);
        assert_command_succeeded(&output);
        assert!(
            !client.exists(),
            "{args:?} must leave the client ledger absent at {}",
            client.display()
        );
    }
}

// ── online with no daemon listening ───────────────────────────────────────────

#[test]
fn online_with_no_daemon_fails_and_names_offline_leaving_an_absent_ledger_absent() {
    let home = tempfile::tempdir().expect("client home");
    let client = client_ledger_path(home.path());

    for (args, hint) in [
        (vec!["queue"], "foundry queue --offline"),
        (vec!["queue", "open"], "foundry queue open --offline"),
        (vec!["queue", "show", "wi_running"], "foundry queue show wi_running --offline"),
    ] {
        assert!(!client.exists(), "precondition: the client ledger starts absent");
        let output = run_foundry(home.path(), &client, DUMMY_ADDR, &args);

        assert!(!output.status.success(), "{args:?} must exit non-zero with no daemon");
        let err = stderr_string(&output);
        assert!(err.contains("--offline"), "{args:?} stderr should mention --offline: {err}");
        assert!(err.contains(hint), "{args:?} stderr should name `{hint}`: {err}");
        assert!(
            !client.exists(),
            "{args:?} must leave the client ledger absent at {}",
            client.display()
        );
    }
}

#[test]
fn online_with_no_daemon_leaves_a_pre_existing_client_ledger_byte_identical() {
    let home = tempfile::tempdir().expect("client home");
    let (client, before) = seed_client_ledger_trap(home.path());

    for args in [
        vec!["queue"],
        vec!["queue", "open"],
        vec!["queue", "show", "wi_running"],
        vec!["queue", "--json"],
    ] {
        let output = run_foundry(home.path(), &client, DUMMY_ADDR, &args);
        assert!(!output.status.success(), "{args:?} must exit non-zero with no daemon");
        let after = std::fs::read(&client).expect("read the client ledger trap");
        assert_eq!(after, before, "{args:?} must leave the client ledger byte-identical");
    }
}

// ── offline recovery ──────────────────────────────────────────────────────────

#[test]
fn offline_queue_renders_the_same_groups_by_id_without_any_daemon() {
    let home = tempfile::tempdir().expect("client home");
    let ledger = NamedTempFile::new().expect("tempfile for the offline ledger");
    seeded_ledger().save(ledger.path()).expect("seed the offline ledger");

    let output = run_foundry(home.path(), ledger.path(), DUMMY_ADDR, &["--offline", "queue"]);
    assert_command_succeeded(&output);
    let out = stdout_string(&output);

    assert_ids_under(&out, "Running", &["wi_running"]);
    assert_ids_under(&out, "Queued", &["wi_submitted", "wi_queued"]);
    assert_ids_under(&out, "Stopped", &["wi_preserved", "wi_needs", "wi_failed"]);
    assert_ids_under(&out, "Settled (last 20)", &["wi_landed", "wi_cancelled"]);
}

#[test]
fn offline_show_and_open_work_without_any_daemon() {
    let home = tempfile::tempdir().expect("client home");
    let ledger = NamedTempFile::new().expect("tempfile for the offline ledger");
    seeded_ledger().save(ledger.path()).expect("seed the offline ledger");

    let show = run_foundry(
        home.path(),
        ledger.path(),
        DUMMY_ADDR,
        &["--offline", "queue", "show", "wi_preserved"],
    );
    assert_command_succeeded(&show);
    assert!(stdout_string(&show).contains("Worktree removed: no"));

    let open = run_foundry(home.path(), ledger.path(), DUMMY_ADDR, &["--offline", "queue", "open"]);
    assert_command_succeeded(&open);
    let out = stdout_string(&open);
    assert!(out.contains("wi_failed"));
    assert!(!out.contains("wi_running"));
}

#[test]
fn offline_over_a_missing_path_renders_empty_groups_and_exits_zero() {
    let home = tempfile::tempdir().expect("client home");
    let missing = home.path().join("absent/work-items.json");

    let output = run_foundry(home.path(), &missing, DUMMY_ADDR, &["--offline", "queue"]);
    assert_command_succeeded(&output);

    let out = stdout_string(&output);
    assert_eq!(out.matches("  (none)").count(), 4, "all four groups empty:\n{out}");
    assert!(!missing.exists(), "a read must not create the ledger");
}

#[test]
fn offline_over_a_malformed_file_exits_non_zero_with_the_parse_error() {
    let home = tempfile::tempdir().expect("client home");
    let ledger = NamedTempFile::new().expect("tempfile for the offline ledger");
    std::fs::write(ledger.path(), b"{ not json").expect("write a malformed ledger");

    let output = run_foundry(home.path(), ledger.path(), DUMMY_ADDR, &["--offline", "queue"]);

    assert!(!output.status.success(), "a malformed ledger must exit non-zero");
    let err = stderr_string(&output);
    assert!(err.contains("could not read the work-item ledger"), "got: {err}");
    assert!(err.contains("malformed JSON"), "the parse error must be named: {err}");
}

// ── item events (queue show) ──────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn online_queue_show_lists_the_items_own_events_in_order() {
    let (addr, ledger, _state) = daemon_over_seeded_ledger().await;
    let home = tempfile::tempdir().expect("client home");

    let output = run_foundry(home.path(), ledger.path(), &addr, &["queue", "show", "wi_preserved"]);
    assert_command_succeeded(&output);
    let out = stdout_string(&output);

    assert!(out.starts_with("Id:               wi_preserved\n"), "record first:\n{out}");
    assert_event_lines(&out, &preserved_events_in_order());
    let other = &seeded_events()[1];
    assert!(
        !out.contains(&other.id),
        "another item's event on the same trace leaked:\n{out}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn online_queue_show_of_an_item_with_no_events_says_so() {
    let (addr, ledger, _state) = daemon_over_seeded_ledger().await;
    let home = tempfile::tempdir().expect("client home");

    let output = run_foundry(home.path(), ledger.path(), &addr, &["queue", "show", "wi_landed"]);
    assert_command_succeeded(&output);
    assert_eq!(event_lines(&stdout_string(&output)), vec!["  (no events)".to_string()]);
}

#[tokio::test(flavor = "multi_thread")]
async fn online_queue_show_json_adds_events_beside_the_unchanged_record_keys() {
    let (addr, ledger, _state) = daemon_over_seeded_ledger().await;
    let home = tempfile::tempdir().expect("client home");

    let output = run_foundry(
        home.path(),
        ledger.path(),
        &addr,
        &["queue", "show", "wi_preserved", "--json"],
    );
    assert_command_succeeded(&output);
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout_string(&output)).expect("--json output must parse");

    let mut keys: Vec<&str> =
        parsed.as_object().expect("object").keys().map(String::as_str).collect();
    keys.sort_unstable();
    let mut expected_keys = vec![
        "events",
        "id",
        "kind",
        "lane",
        "objective",
        "origin",
        "care",
        "preservation_ref",
        "project",
        "reason",
        "settled_at",
        "started_at",
        "state",
        "submitted_at",
        "trace_id",
        "verdict",
        "worktree",
        "worktree_removed",
    ];
    expected_keys.sort_unstable();
    assert_eq!(keys, expected_keys);
    assert_eq!(parsed["id"], serde_json::json!("wi_preserved"));
    assert_eq!(parsed["verdict"], serde_json::json!("remainder"));
    assert_eq!(parsed["worktree_removed"], serde_json::json!(false));
    assert_eq!(json_event_ids_and_types(&parsed), ids_and_types(&preserved_events_in_order()));
    assert_eq!(parsed["events"][2]["state"], serde_json::json!("preserved"));
}

#[tokio::test(flavor = "multi_thread")]
async fn online_queue_show_leaves_absent_client_ledger_and_events_paths_absent() {
    let (addr, _ledger, _state) = daemon_over_seeded_ledger().await;
    let home = tempfile::tempdir().expect("client home");
    let client_ledger = client_ledger_path(home.path());
    let client_events = home.path().join(".foundry/events");

    for args in [
        vec!["queue", "show", "wi_preserved"],
        vec!["queue", "show", "wi_preserved", "--json"],
    ] {
        let output =
            run_foundry_with_events(home.path(), &client_ledger, &client_events, &addr, &args);
        assert_command_succeeded(&output);
        assert!(
            stdout_string(&output).contains(&preserved_events_in_order()[0].id),
            "the daemon's events must be rendered"
        );
        assert!(!client_ledger.exists(), "{args:?} must leave the client ledger absent");
        assert!(!client_events.exists(), "{args:?} must leave the client events dir absent");
    }
}

#[test]
fn offline_queue_show_lists_the_same_events_in_the_same_order_from_files_alone() {
    let home = tempfile::tempdir().expect("client home");
    let ledger = NamedTempFile::new().expect("tempfile for the offline ledger");
    seeded_ledger().save(ledger.path()).expect("seed the offline ledger");
    let events_dir = home.path().join("events");
    write_events(&events_dir, &seeded_events());

    let human = run_foundry_with_events(
        home.path(),
        ledger.path(),
        &events_dir,
        DUMMY_ADDR,
        &["--offline", "queue", "show", "wi_preserved"],
    );
    assert_command_succeeded(&human);
    assert_event_lines(&stdout_string(&human), &preserved_events_in_order());

    let json = run_foundry_with_events(
        home.path(),
        ledger.path(),
        &events_dir,
        DUMMY_ADDR,
        &["--offline", "queue", "show", "wi_preserved", "--json"],
    );
    assert_command_succeeded(&json);
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout_string(&json)).expect("--json output must parse");
    assert_eq!(json_event_ids_and_types(&parsed), ids_and_types(&preserved_events_in_order()));
}

#[test]
fn offline_queue_show_with_a_missing_events_dir_prints_no_events_and_creates_nothing() {
    let home = tempfile::tempdir().expect("client home");
    let ledger = NamedTempFile::new().expect("tempfile for the offline ledger");
    seeded_ledger().save(ledger.path()).expect("seed the offline ledger");
    let events_dir = home.path().join("absent-events");

    let output = run_foundry_with_events(
        home.path(),
        ledger.path(),
        &events_dir,
        DUMMY_ADDR,
        &["--offline", "queue", "show", "wi_preserved"],
    );
    assert_command_succeeded(&output);
    assert_eq!(event_lines(&stdout_string(&output)), vec!["  (no events)".to_string()]);
    assert!(!events_dir.exists(), "a read must not create the events directory");
}

// ── help surface ──────────────────────────────────────────────────────────────

#[test]
fn foundry_help_lists_queue_reads_and_owner_controls() {
    let home = tempfile::tempdir().expect("client home");
    let output =
        run_foundry(home.path(), &client_ledger_path(home.path()), DUMMY_ADDR, &["--help"]);
    assert_command_succeeded(&output);

    let out = stdout_string(&output);
    for expected in [
        "queue",
        "queue show",
        "queue open",
        "queue answer",
        "queue close",
        "queue cancel",
    ] {
        assert!(out.contains(expected), "`foundry --help` should name '{expected}':\n{out}");
    }
}

#[test]
fn queue_help_lists_reads_owner_controls_and_both_flags() {
    let home = tempfile::tempdir().expect("client home");
    let output = run_foundry(
        home.path(),
        &client_ledger_path(home.path()),
        DUMMY_ADDR,
        &["queue", "--help"],
    );
    assert_command_succeeded(&output);

    let out = stdout_string(&output);
    for expected in [
        "queue show",
        "queue open",
        "show",
        "open",
        "answer",
        "close",
        "cancel",
        "--json",
        "--offline",
    ] {
        assert!(
            out.contains(expected),
            "`foundry queue --help` should name '{expected}':\n{out}"
        );
    }
}

async fn control_client(
    addr: &str,
) -> foundryd::proto::foundry_client::FoundryClient<tonic::transport::Channel> {
    foundryd::proto::foundry_client::FoundryClient::connect(addr.to_string())
        .await
        .unwrap()
}

async fn mutate(
    client: &mut foundryd::proto::foundry_client::FoundryClient<tonic::transport::Channel>,
    close: bool,
    id: &str,
    reason: &str,
    origin: &str,
) -> Result<foundryd::proto::WorkItem, tonic::Status> {
    use foundryd::proto::{CancelWorkItemRequest, CloseWorkItemRequest};
    if close {
        Ok(client
            .close_work_item(CloseWorkItemRequest {
                id: id.to_string(),
                reason: reason.to_string(),
                operator_origin: origin.to_string(),
            })
            .await?
            .into_inner()
            .item
            .unwrap())
    } else {
        Ok(client
            .cancel_work_item(CancelWorkItemRequest {
                id: id.to_string(),
                operator_origin: origin.to_string(),
            })
            .await?
            .into_inner()
            .item
            .unwrap())
    }
}

fn log_bytes(dir: &std::path::Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    if !dir.exists() {
        return vec![];
    }
    let mut files: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
    files.sort();
    files
        .into_iter()
        .map(|p| {
            let bytes = std::fs::read(&p).unwrap();
            (p, bytes)
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_controls_cover_every_state_and_preserve_exact_identity_and_evidence() {
    for close in [true, false] {
        for state in [
            WorkItemState::Submitted,
            WorkItemState::Queued,
            WorkItemState::Running,
            WorkItemState::Landed,
            WorkItemState::Preserved,
            WorkItemState::NeedsDecision,
            WorkItemState::Failed,
            WorkItemState::Cancelled,
        ] {
            assert_owner_control_state(close, state).await;
        }
    }
}

async fn assert_owner_control_state(close: bool, state: WorkItemState) {
    use foundryd::proto::WatchRequest;
    let root = tempfile::tempdir().unwrap();
    let ledger = root.path().join("ledger.json");
    let events = root.path().join("events");
    let mut target = seeded_ledger().find("wi_preserved").unwrap().clone();
    target.state = state;
    let mut sibling = target.clone();
    sibling.id = "wi_same_project_and_trace".to_string();
    WorkItemStore {
        version: 1,
        items: vec![target.clone(), sibling.clone()],
    }
    .save(&ledger)
    .unwrap();
    let prior = lifecycle_event(&target.id, EventType::WorkItemSettled, state, 5_000);
    write_events(&events, std::slice::from_ref(&prior));
    let history = log_bytes(&events);
    let bytes = std::fs::read(&ledger).unwrap();
    let addr = start_server(make_service(ledger.clone(), root.path())).await;
    let mut client = control_client(&addr).await;
    let mut watch = client
        .watch(WatchRequest {
            project: String::new(),
        })
        .await
        .unwrap()
        .into_inner();
    let result = mutate(
        &mut client,
        close,
        &target.id,
        "owner discharged obligation",
        "host ops: reviewed evidence",
    )
    .await;
    let allowed = if close {
        state.is_open()
    } else {
        matches!(state, WorkItemState::Submitted | WorkItemState::Queued)
    };
    if !allowed {
        assert_eq!(
            result.unwrap_err().code(),
            tonic::Code::FailedPrecondition,
            "{state:?}, close={close}"
        );
        assert_eq!(std::fs::read(&ledger).unwrap(), bytes);
        assert_eq!(log_bytes(&events), history);
        assert!(tokio::time::timeout(Duration::from_millis(30), watch.message()).await.is_err());
        return;
    }
    assert_cancelled_evidence(
        result.unwrap(),
        (&target, &sibling),
        (&ledger, &events),
        &history,
        &prior,
        &mut watch,
        close,
    )
    .await;
}

async fn assert_cancelled_evidence(
    response: foundryd::proto::WorkItem,
    subjects: (&WorkItem, &WorkItem),
    paths: (&std::path::Path, &std::path::Path),
    history: &[(std::path::PathBuf, Vec<u8>)],
    prior: &Event,
    watch: &mut tonic::Streaming<foundryd::proto::WatchResponse>,
    close: bool,
) {
    let (target, sibling) = subjects;
    let (ledger, events) = paths;

    assert_eq!(response.id, target.id);
    assert_eq!(response.state, "cancelled");
    let reason = if close {
        "owner discharged obligation"
    } else {
        "cancelled by operator"
    };
    assert_eq!(response.reason, reason);
    assert_eq!(response.trace_id, target.trace_id);
    assert_eq!(response.preservation_ref, target.disposition.as_ref().unwrap().preservation_ref);
    assert_eq!(response.worktree_removed, Some(false));
    let stored = WorkItemStore::load(ledger).unwrap();
    assert_eq!(stored.find(&sibling.id), Some(sibling));
    let cancelled = stored.find(&target.id).unwrap();
    let action = cancelled.operator_action.as_ref().unwrap();
    assert_eq!(action.command, if close { "close" } else { "cancel" });
    assert_eq!(action.origin, "host ops: reviewed evidence");
    assert_eq!(action.previous_state, target.state);
    assert_eq!(action.previous_reason, target.reason);
    assert_eq!(action.previous_settled_at, target.settled_at);
    let mut expected = target.clone();
    expected.state = WorkItemState::Cancelled;
    expected.reason = reason.to_string();
    expected.settled_at = cancelled.settled_at;
    expected.operator_action = cancelled.operator_action.clone();
    assert_eq!(cancelled, &expected);
    assert!(cancelled.settled_at.unwrap() > target.settled_at.unwrap());
    let watched = tokio::time::timeout(Duration::from_secs(2), watch.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(watched.event_type, "work_item_cancelled");
    assert_eq!(watched.project, target.project);
    assert_eq!(watched.trace_id, target.trace_id.clone().unwrap());
    let payload: serde_json::Value = serde_json::from_str(&watched.payload_json).unwrap();
    assert_eq!(
        payload,
        serde_json::to_value(WorkItemEventPayload::from_item(cancelled)).unwrap()
    );
    for (path, prior_bytes) in history {
        assert!(std::fs::read(path).unwrap().starts_with(prior_bytes));
    }
    let records = foundry_sdk::work_item_events::read_work_item_events(events, &target.id).unwrap();
    assert_eq!(records[0].event_id, prior.id);
    assert_eq!(records[0].payload.state, target.state);
    assert_eq!(records[1].event_id, watched.event_id);
    assert_eq!(records[1].event_type, EventType::WorkItemCancelled);
    assert_eq!(records[1].trace_id, target.trace_id);
    assert_eq!(serde_json::to_value(&records[1].payload).unwrap(), payload);
    assert_eq!(records.len(), 2);
    assert!(tokio::time::timeout(Duration::from_millis(30), watch.message()).await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_control_faults_leave_ledger_and_event_bytes_untouched() {
    let (addr, ledger, root) = daemon_over_seeded_ledger().await;
    let mut client = control_client(&addr).await;
    let mut watch = client
        .watch(foundryd::proto::WatchRequest {
            project: String::new(),
        })
        .await
        .unwrap()
        .into_inner();
    let events = root.path().join("events");
    let history = log_bytes(&events);
    let original = std::fs::read(ledger.path()).unwrap();
    for close in [true, false] {
        for (id, reason, origin, code) in [
            ("wi_missing", "reason", "host ops", tonic::Code::NotFound),
            (" ", "reason", "host ops", tonic::Code::InvalidArgument),
            ("wi_preserved", "reason", " \n", tonic::Code::InvalidArgument),
        ] {
            assert_eq!(
                mutate(&mut client, close, id, reason, origin).await.unwrap_err().code(),
                code
            );
            assert_eq!(std::fs::read(ledger.path()).unwrap(), original);
            assert_eq!(log_bytes(&events), history);
        }
    }
    for reason in ["", " \n\t"] {
        assert_eq!(
            mutate(&mut client, true, "wi_preserved", reason, "host ops")
                .await
                .unwrap_err()
                .code(),
            tonic::Code::InvalidArgument
        );
        assert_eq!(std::fs::read(ledger.path()).unwrap(), original);
        assert_eq!(log_bytes(&events), history);
    }
    // A directory at the exact atomic-replacement temp path fails even as root.
    std::fs::create_dir(ledger.path().with_extension("json.tmp")).unwrap();
    for (close, id) in [(true, "wi_preserved"), (false, "wi_submitted")] {
        assert_eq!(
            mutate(&mut client, close, id, "reason", "host ops").await.unwrap_err().code(),
            tonic::Code::Internal
        );
        assert_eq!(std::fs::read(ledger.path()).unwrap(), original);
        assert_eq!(log_bytes(&events), history);
    }
    std::fs::remove_dir(ledger.path().with_extension("json.tmp")).unwrap();
    std::fs::write(ledger.path(), b"malformed ledger").unwrap();
    for close in [true, false] {
        assert_eq!(
            mutate(&mut client, close, "wi_preserved", "reason", "host ops")
                .await
                .unwrap_err()
                .code(),
            tonic::Code::FailedPrecondition
        );
        assert_eq!(std::fs::read(ledger.path()).unwrap(), b"malformed ledger");
        assert_eq!(log_bytes(&events), history);
    }
    assert!(tokio::time::timeout(Duration::from_millis(30), watch.message()).await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_owner_controls_settle_once_and_keep_unrelated_writes() {
    let (addr, ledger, root) = daemon_over_seeded_ledger().await;
    let before = WorkItemStore::load(ledger.path()).unwrap();
    let mut one = control_client(&addr).await;
    let mut two = one.clone();
    let mut three = one.clone();
    let (a, b, c) = tokio::join!(
        mutate(&mut one, true, "wi_preserved", "first reason", "host first"),
        mutate(&mut two, true, "wi_preserved", "second reason", "host second"),
        mutate(&mut three, false, "wi_submitted", "unused", "host third"),
    );
    let winner = match (a, b) {
        (Ok(item), Err(error)) | (Err(error), Ok(item)) => {
            assert_eq!(error.code(), tonic::Code::FailedPrecondition);
            item
        }
        other => panic!("expected exactly one successful settlement: {other:?}"),
    };
    assert_eq!(winner.id, "wi_preserved");
    assert_eq!(c.unwrap().id, "wi_submitted");
    let after = WorkItemStore::load(ledger.path()).unwrap();
    assert_eq!(after.find("wi_preserved").unwrap().reason, winner.reason);
    assert_eq!(after.find("wi_submitted").unwrap().state, WorkItemState::Cancelled);
    for item in before.items.iter().filter(|i| i.id != "wi_preserved" && i.id != "wi_submitted") {
        assert_eq!(after.find(&item.id), Some(item));
    }
    let events = root.path().join("events");
    let records =
        foundry_sdk::work_item_events::read_work_item_events(&events, "wi_preserved").unwrap();
    let cancellations: Vec<_> = records
        .iter()
        .filter(|e| e.event_type == EventType::WorkItemCancelled)
        .collect();
    assert_eq!(cancellations.len(), 1);
    assert_eq!(cancellations[0].payload.item_id, "wi_preserved");
    assert_eq!(cancellations[0].payload.reason, winner.reason);
    let other =
        foundry_sdk::work_item_events::read_work_item_events(&events, "wi_submitted").unwrap();
    assert_eq!(other[0].payload.item_id, "wi_submitted");
    assert_eq!(other[0].payload.reason, "cancelled by operator");
    assert_eq!(other.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn close_refuses_typed_results_until_their_root_cleanup_finishes() {
    let (addr, ledger, state) = daemon_over_seeded_ledger().await;
    let mut client = control_client(&addr).await;
    for (id, result_state) in [
        ("wi_preserved", WorkItemState::Preserved),
        ("wi_failed", WorkItemState::Failed),
        ("wi_needs", WorkItemState::NeedsDecision),
    ] {
        let mut store = WorkItemStore::load(ledger.path()).unwrap();
        let owner = store.find_mut(id).unwrap();
        owner.state = result_state;
        owner.started_root = Some(Event::new(
            EventType::ExecutionRequested,
            owner.project.clone(),
            Throttle::Full,
            serde_json::json!({"workflow":"task"}),
        ));
        owner.execution_completed = false;
        store.save(ledger.path()).unwrap();
        let before = std::fs::read(ledger.path()).unwrap();
        let history = log_bytes(&state.path().join("events"));
        let error = mutate(&mut client, true, id, "stop", "owner").await.unwrap_err();
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        assert_eq!(std::fs::read(ledger.path()).unwrap(), before);
        assert_eq!(log_bytes(&state.path().join("events")), history);

        let mut store = WorkItemStore::load(ledger.path()).unwrap();
        store.find_mut(id).unwrap().execution_completed = true;
        store.save(ledger.path()).unwrap();
        assert_eq!(
            mutate(&mut client, true, id, "stop", "owner").await.unwrap().state,
            "cancelled"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_cli_owner_controls_forward_origin_and_never_write_client_files() {
    let (addr, ledger, state) = daemon_over_seeded_ledger().await;
    let home = tempfile::tempdir().unwrap();
    let client_ledger = home.path().join("client-ledger.json");
    let client_events = home.path().join("events");
    std::fs::write(&client_ledger, b"client sentinel").unwrap();
    write_events(&client_events, &seeded_events());
    let history = log_bytes(&client_events);
    for args in [
        vec![
            "queue",
            "close",
            "wi_preserved",
            "--reason",
            "owner reviewed",
            "--origin",
            "desk note",
        ],
        vec!["queue", "cancel", "wi_submitted", "--origin", "desk note"],
    ] {
        let output =
            run_foundry_with_events(home.path(), &client_ledger, &client_events, &addr, &args);
        assert_command_succeeded(&output);
    }
    assert_cli_cancelled(
        home.path(),
        &client_ledger,
        &client_events,
        &addr,
        ledger.path(),
        state.path(),
    );
    let daemon_bytes = std::fs::read(ledger.path()).unwrap();
    let daemon_history = log_bytes(&state.path().join("events"));
    for (addr, args, expected) in [
        (
            addr.as_str(),
            vec!["queue", "close", "wi_running", "--reason", "stop"],
            "The system is not in a state required for the operation's execution",
        ),
        (
            addr.as_str(),
            vec!["queue", "cancel", "wi_missing"],
            "Some requested entity was not found",
        ),
        (
            addr.as_str(),
            vec!["queue", "close", "wi_failed", "--reason", " "],
            "Client specified an invalid argument",
        ),
        (
            addr.as_str(),
            vec![
                "queue",
                "close",
                "wi_failed",
                "--reason",
                "stop",
                "--offline",
            ],
            "--offline is not supported",
        ),
        (
            addr.as_str(),
            vec!["queue", "cancel", "wi_queued", "--offline"],
            "--offline is not supported",
        ),
        (
            DUMMY_ADDR,
            vec!["queue", "close", "wi_failed", "--reason", "stop"],
            "foundryd is not reachable",
        ),
        (DUMMY_ADDR, vec!["queue", "cancel", "wi_queued"], "foundryd is not reachable"),
    ] {
        let out = run_foundry_with_events(home.path(), &client_ledger, &client_events, addr, &args);
        assert!(!out.status.success());
        let error = String::from_utf8(out.stderr).unwrap();
        assert!(error.contains(expected), "{error}");
        assert_eq!(std::fs::read(&client_ledger).unwrap(), b"client sentinel");
        assert_eq!(log_bytes(&client_events), history);
        assert_eq!(std::fs::read(ledger.path()).unwrap(), daemon_bytes);
        assert_eq!(log_bytes(&state.path().join("events")), daemon_history);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queue_answer_records_one_answer_to_the_question_queue_open_prints() {
    let home = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let ledger = state.path().join("work-items.json");
    seeded_ledger().save(&ledger).unwrap();
    let journal = state.path().join("executive.json");
    let asked = serde_json::json!({"investigations":[{"view":{
        "id":"ex1","project":"alpha","origin":"standing","kind":"repair",
        "state":"needs_attention","title":"A release failed in alpha",
        "updates":[{"at":"2026-10-18T11:00:00+00:00","detail":"Start it again?"}],
        "question":{"text":"Start it again?","options":[
            {"id":"repeat","label":"Start it again","effect":"Start it now."},
            {"id":"close","label":"Close it","effect":"Close the failed work.","recommended":true}
        ]}
    }}]});
    std::fs::write(&journal, asked.to_string()).unwrap();
    let addr = start_server(make_service(ledger.clone(), state.path())).await;
    let client_ledger = client_ledger_path(home.path());
    let run = |addr: &str, args: &[&str]| run_foundry(home.path(), &client_ledger, addr, args);

    let shown = stdout_string(&run(&addr, &["queue", "open"]));
    let next = "foundry queue answer ex1 --option close";
    assert!(shown.contains(&format!("next: {next}\n")), "{shown}");
    assert!(shown.contains("close   Close it (recommended)\n"), "{shown}");

    let before = std::fs::read(&journal).unwrap();
    for (addr, args, expected) in [
        (
            &*addr,
            &["queue", "answer", "ex1", "--option", "retry"][..],
            "it offers: repeat, close",
        ),
        (
            &addr,
            &["queue", "answer", "ex9", "--option", "close"],
            "question 'ex9' not found",
        ),
        (
            &addr,
            &["queue", "answer", "ex1", "--option", "close", "--offline"],
            "--offline is not supported",
        ),
        (
            DUMMY_ADDR,
            &["queue", "answer", "ex1", "--option", "close"],
            "foundryd is not reachable",
        ),
    ] {
        let refused = run(addr, args);
        assert!(!refused.status.success(), "{args:?}");
        assert!(stderr_string(&refused).contains(expected), "{}", stderr_string(&refused));
    }
    assert_eq!(std::fs::read(&journal).unwrap(), before, "a refused answer changes nothing");

    let args: Vec<&str> = next.split(' ').skip(1).collect();
    let answered = run(&addr, &args);
    assert_command_succeeded(&answered);
    assert!(
        stdout_string(&answered)
            .starts_with("Answered: Start it again?\nClose it: Close the failed work.\n"),
        "{}",
        stdout_string(&answered)
    );
    let recorded = std::fs::read(&journal).unwrap();
    let parsed: serde_json::Value = serde_json::from_slice(&recorded).unwrap();
    let record = &parsed["investigations"][0];
    assert_eq!(record["answer"]["option_id"], "close");
    assert_eq!(record["replies"].as_object().unwrap().len(), 1);

    let again = run(&addr, &args);
    assert_command_succeeded(&again);
    assert!(stdout_string(&again).starts_with("Already answered: A release failed in alpha\n"));
    let other = run(&addr, &["queue", "answer", "ex1", "--option", "repeat"]);
    assert!(!other.status.success(), "another answer comes too late");
    assert_eq!(std::fs::read(&journal).unwrap(), recorded, "one answer is recorded");
    assert!(!client_ledger.exists(), "the client reads and writes no store of its own");
}

fn assert_cli_cancelled(
    home: &std::path::Path,
    client_ledger: &std::path::Path,
    client_events: &std::path::Path,
    addr: &str,
    ledger: &std::path::Path,
    state: &std::path::Path,
) {
    let host = Command::new("hostname").output().unwrap();
    let origin = format!("host {}: desk note", String::from_utf8(host.stdout).unwrap().trim());
    let store = WorkItemStore::load(ledger).unwrap();
    for id in ["wi_preserved", "wi_submitted"] {
        let item = store.find(id).unwrap();
        assert_eq!(item.operator_action.as_ref().unwrap().origin, origin);
        assert_eq!(item.origin, "integration-test");
        assert_eq!(item.state, WorkItemState::Cancelled);
        assert_eq!(
            item.reason,
            if id == "wi_preserved" {
                "owner reviewed"
            } else {
                "cancelled by operator"
            }
        );
        let events =
            foundry_sdk::work_item_events::read_work_item_events(&state.join("events"), id)
                .unwrap();
        let cancelled =
            events.iter().find(|e| e.event_type == EventType::WorkItemCancelled).unwrap();
        assert_eq!(cancelled.payload.item_id, id);
        assert_eq!(cancelled.payload.operator_action.as_ref().unwrap().origin, origin);
    }
    let shown = run_foundry_with_events(
        home,
        client_ledger,
        client_events,
        addr,
        &["queue", "show", "wi_preserved", "--json"],
    );
    assert_command_succeeded(&shown);
    let record: serde_json::Value = serde_json::from_slice(&shown.stdout).unwrap();
    assert_eq!(record["id"], "wi_preserved");
    assert_eq!(record["operator_action"]["origin"], origin);
    assert_eq!(record["operator_action"]["previous_reason"], "reason for wi_preserved");
    assert_eq!(record["preservation_ref"], "foundry/majors/serde");
    assert_eq!(record["worktree_removed"], false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_cli_resume_links_exact_parent_forwards_context_and_leaves_client_stores_untouched()
{
    let state = tempfile::tempdir().unwrap();
    let (addr, store, parent) = resume_cli_fixture(state.path()).await;
    let ledger = state.path().join("work-items.json");
    let home = tempfile::tempdir().unwrap();
    let client_ledger = home.path().join("client-ledger.json");
    let client_events = home.path().join("events");
    std::fs::write(&client_ledger, "client sentinel").unwrap();
    write_events(&client_events, &seeded_events());
    let history = log_bytes(&client_events);
    let output = run_foundry_with_events(
        home.path(),
        &client_ledger,
        &client_events,
        &addr,
        &[
            "queue",
            "resume",
            "wi_preserved",
            "--origin",
            "finish from desk",
        ],
    );
    assert_command_succeeded(&output);
    let after = WorkItemStore::load(&ledger).unwrap();
    assert_eq!(after.find("wi_preserved"), Some(&parent));
    let child = after
        .items
        .iter()
        .find(|item| item.resumes.as_deref() == Some("wi_preserved"))
        .unwrap();
    assert_ne!(child.id, parent.id);
    assert_eq!(child.project, parent.project);
    assert_eq!(child.objective, parent.objective);
    assert_eq!(child.origin, parent.origin);
    let hostname = String::from_utf8(Command::new("hostname").output().unwrap().stdout).unwrap();
    assert_eq!(
        child.operator_action.as_ref().unwrap().origin,
        format!("host {}: finish from desk", hostname.trim())
    );
    assert!(String::from_utf8(output.stdout).unwrap().contains("wi_preserved"));
    let shown = run_foundry_with_events(
        home.path(),
        &client_ledger,
        &client_events,
        &addr,
        &["queue", "show", &child.id, "--json"],
    );
    assert_command_succeeded(&shown);
    let json: serde_json::Value = serde_json::from_slice(&shown.stdout).unwrap();
    assert_eq!(json["resumes"], parent.id);
    for (id, options, expected) in [
        ("wi_running", vec![], "The system is not in a state"),
        ("wi_absent", vec![], "Some requested entity was not found"),
        (" ", vec![], "Client specified an invalid argument"),
        ("wi_preserved", vec!["--offline"], "--offline is not supported"),
    ] {
        let mut args = vec!["queue", "resume", id];
        args.extend(options);
        let out =
            run_foundry_with_events(home.path(), &client_ledger, &client_events, &addr, &args);
        assert!(!out.status.success());
        assert!(String::from_utf8(out.stderr).unwrap().contains(expected));
    }
    assert_eq!(std::fs::read(&client_ledger).unwrap(), b"client sentinel");
    assert_eq!(log_bytes(&client_events), history);
    for item in &store.items {
        assert_eq!(after.find(&item.id), Some(item));
    }
}

async fn resume_cli_fixture(state: &std::path::Path) -> (String, WorkItemStore, WorkItem) {
    use foundry_sdk::registry::{ActionFlags, ProjectEntry, Stack};
    let repo = state.join("repo");
    std::fs::create_dir(&repo).unwrap();
    for args in [
        vec!["init", "-b", "main"],
        vec!["config", "user.email", "test@example.com"],
        vec!["config", "user.name", "Test"],
        vec!["commit", "--allow-empty", "-m", "base"],
    ] {
        assert!(
            Command::new("git")
                .current_dir(&repo)
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    let ledger = state.join("work-items.json");
    let mut store = seeded_ledger();
    let parent = store.find_mut("wi_preserved").unwrap();
    parent.disposition.as_mut().unwrap().preservation_ref = Some("main".to_string());
    let parent = parent.clone();
    store.save(&ledger).unwrap();
    let registry = Registry {
        version: 2,
        projects: vec![ProjectEntry {
            name: "beta".to_string(),
            path: repo.to_str().unwrap().to_string(),
            stack: Stack::Rust,
            agent: "claude".to_string(),
            repo: String::new(),
            branch: "main".to_string(),
            skip: None,
            notes: None,
            actions: ActionFlags::default(),
            install: None,
            installs_skill: None,
            timeout_secs: None,
            audit_exceptions: vec![],
            update_policy: None,
        }],
    };
    let addr = start_server(make_service_with_registry(ledger.clone(), state, registry)).await;
    (addr, store, parent)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queue_show_and_json_read_automatic_supersession_from_daemon_ledger() {
    let state = tempfile::tempdir().unwrap();
    let (addr, mut store, parent) = resume_cli_fixture(state.path()).await;
    let ledger = state.path().join("work-items.json");
    let repo = state.path().join("repo");
    let commit = Command::new("git")
        .current_dir(&repo)
        .args(["rev-parse", "main"])
        .output()
        .unwrap();
    assert!(commit.status.success());
    let commit = String::from_utf8(commit.stdout).unwrap().trim().to_string();
    let running = WorkItem::dispatched(
        WorkItemSpec {
            project: parent.project.clone(),
            objective: "ordinary landing".into(),
            kind: WorkItemKind::Task,
            lane: WorkLane::Interactive,
            origin: "test".into(),
            trace_id: Some(foundry_sdk::event::mint_trace_id()),
        },
        UtcDateTime::now(),
    );
    store.upsert(running.clone());
    store.save(&ledger).unwrap();
    let registry: Registry = serde_json::from_value(serde_json::json!({
        "version":2, "projects":[{"name":"beta", "path":repo, "stack":"rust",
            "agent":"claude", "repo":"", "branch":"main"}]
    }))
    .unwrap();
    let mut engine =
        Engine::new().with_event_writer(Arc::new(EventWriter::new(state.path().join("events"))));
    engine.register(Box::new(foundry_blocks::blocks::SettleWorkItem::with_registry(
        ledger,
        Arc::new(RwLock::new(registry)),
    )));
    let terminal = Event::new(
        EventType::TaskRunCompleted,
        parent.project.clone(),
        Throttle::Full,
        serde_json::json!({"project":parent.project, "success":true,"landed":true,
            "summary":"ordinary landing", "preservation_ref":commit,"verdict":"complete"}),
    )
    .with_trace_id(running.trace_id);
    engine.process(terminal).await;
    let home = tempfile::tempdir().unwrap();
    let client_ledger = home.path().join("absent-client-ledger.json");
    let client_events = home.path().join("absent-client-events");
    let reason = format!("superseded by {commit}");
    let human = run_foundry_with_events(
        home.path(),
        &client_ledger,
        &client_events,
        &addr,
        &["queue", "show", &parent.id],
    );
    assert_command_succeeded(&human);
    let human = String::from_utf8(human.stdout).unwrap();
    assert!(human.contains(&reason));
    assert!(
        human
            .lines()
            .any(|line| line.starts_with("Landed commit:") && line.ends_with(&commit))
    );
    let json = run_foundry_with_events(
        home.path(),
        &client_ledger,
        &client_events,
        &addr,
        &["queue", "show", &parent.id, "--json"],
    );
    assert_command_succeeded(&json);
    let json: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(json["id"], parent.id);
    assert_eq!(json["state"], "landed");
    assert_eq!(json["reason"], reason);
    assert_eq!(json["landed_commit"], commit);
    assert_eq!(json["preservation_ref"], "main");
    assert_eq!(json["events"][0]["reason"], reason);
    assert!(!client_ledger.exists());
    assert!(!client_events.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconcile_cli_prints_daemon_invocation_and_rejects_offline() {
    let state = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let absent_client_ledger = home.path().join("client-ledger.json");
    let ledger = state.path().join("work-items.json");
    WorkItemStore::default().save(&ledger).unwrap();
    let addr = start_server(make_service(ledger, state.path())).await;
    let output = run_foundry(home.path(), &absent_client_ledger, &addr, &["queue", "reconcile"]);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let markdown = String::from_utf8(output.stdout).unwrap();
    let report = state
        .path()
        .join("reconcile")
        .join(format!("{}.md", UtcDateTime::now().format("%Y-%m-%d")));
    assert_eq!(markdown, std::fs::read_to_string(report).unwrap());
    assert!(markdown.contains(
        "Settled: 0; orphan worktrees: 0; orphan branches: 0; broken items: 0; unresolved: 0"
    ));
    assert!(!absent_client_ledger.exists());
    let rejected = run_foundry(
        home.path(),
        &absent_client_ledger,
        &addr,
        &["queue", "reconcile", "--offline"],
    );
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("requires the daemon"));
    let unavailable =
        run_foundry(home.path(), &absent_client_ledger, DUMMY_ADDR, &["queue", "reconcile"]);
    assert!(!unavailable.status.success());
    assert!(!absent_client_ledger.exists());
}

// ── escalated campaigns wait on their owner too ───────────────────────────────

const RECORDED_REASON: &str = "campaign cycle budget exhausted (6)";
const LOGGED_REASON: &str = "owner decision required";

fn campaign(name: &str, status: CampaignStatus) -> Campaign {
    let mut campaign: Campaign = serde_json::from_value(serde_json::json!({
        "name": name, "project": "mojentic", "mission": "recover",
        "done_evidence": [{"kind": "review", "statement": "recovered"}],
        "budget": {"max_cycles": 6}, "cycles_completed": 6, "cycles_landed": 6,
        "authorized_by": "stacey"
    }))
    .expect("campaign");
    campaign.status = status;
    campaign
}

/// Production on 2026-10-11: `recorded` escalated after its last cycle landed
/// and has no open ledger item; `legacy` escalated before the record existed,
/// so its reason is only in the event log; `busy` waits on nobody.
fn seed_campaigns(path: &std::path::Path, events_dir: &std::path::Path) {
    let mut recorded = campaign("recorded", CampaignStatus::Escalated);
    recorded.open_escalation = Some(foundry_sdk::campaign::CampaignEscalation {
        reason: RECORDED_REASON.to_string(),
        escalated_at: at(6_000),
        cycles_completed: 6,
        cycles_landed: 6,
        question: None,
        choices: vec![],
        from_event_log: false,
    });
    CampaignStore {
        findings: vec![],
        initiatives: vec![],
        version: 1,
        campaigns: vec![
            recorded,
            campaign("legacy", CampaignStatus::Escalated),
            campaign("busy", CampaignStatus::Active),
        ],
    }
    .save(path)
    .expect("save campaigns");
    let mut logged = Event::new(
        EventType::CampaignEscalated,
        "mojentic".to_string(),
        Throttle::Full,
        Event::serialize_payload(&foundry_sdk::payload::CampaignTerminalPayload {
            campaign: "legacy".to_string(),
            project: "mojentic".to_string(),
            reason: LOGGED_REASON.to_string(),
            cycles_completed: 3,
            cycles_landed: 2,
        })
        .expect("payload"),
    );
    logged.occurred_at = at(5_500);
    write_events(events_dir, &[logged]);
}

fn assert_open_rows(out: &str, present: &[(&str, &str)], absent: &[&str]) {
    let open = section_after(out, "Stopped");
    for (name, reason) in present {
        let row = open
            .lines()
            .find(|line| line.trim_start().starts_with(&format!("campaign  {name} ")))
            .unwrap_or_else(|| panic!("no row for campaign {name} in:\n{out}"));
        assert!(row.contains("escalated") && row.contains(reason), "row '{row}'");
        assert!(open.contains(&format!("next: foundry campaign show {name} (decide")), "{out}");
    }
    for name in absent {
        assert!(!open.contains(&format!("campaign  {name} ")), "{name} must not appear:\n{out}");
    }
}

fn escalated_names(parsed: &serde_json::Value) -> Vec<String> {
    parsed["escalated_campaigns"]
        .as_array()
        .expect("escalated_campaigns array")
        .iter()
        .map(|row| row["name"].as_str().expect("name").to_string())
        .collect()
}

/// Escalated campaigns no executive has looked at wait for their owner.
fn assert_waiting_campaigns(out: &str, present: &[(&str, &str)], absent: &[&str]) {
    let waiting = section_after(out, "Needs you");
    for (name, reason) in present {
        assert!(waiting.contains(&format!("campaign {name} stopped: {reason}")), "{out}");
        assert!(
            waiting.contains(&format!("next: foundry campaign show {name} (decide")),
            "{out}"
        );
    }
    for name in absent {
        assert!(!out.contains(&format!("campaign {name} ")), "{name} must not appear:\n{out}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn online_queue_open_lists_escalated_campaigns_beside_the_open_items() {
    let ledger = NamedTempFile::new().expect("ledger");
    seeded_ledger().save(ledger.path()).expect("seed ledger");
    let state = tempfile::tempdir().expect("daemon state");
    let daemon_campaigns = state.path().join("campaigns.json");
    seed_campaigns(&daemon_campaigns, &state.path().join("events"));
    let service = make_service_with_campaigns(
        ledger.path().to_path_buf(),
        state.path(),
        Registry {
            version: 2,
            projects: vec![],
        },
        daemon_campaigns,
    );
    let addr = start_server(service).await;
    let home = tempfile::tempdir().expect("client home");
    let run = |args: &[&str]| {
        let output = run_foundry(home.path(), ledger.path(), &addr, args);
        assert_command_succeeded(&output);
        stdout_string(&output)
    };

    let present = [("legacy", LOGGED_REASON), ("recorded", RECORDED_REASON)];
    for args in [&["queue", "open"][..], &["queue"][..]] {
        let out = run(args);
        assert_ids_under(&out, "Foundry is on it", &["wi_preserved", "wi_needs", "wi_failed"]);
        assert_waiting_campaigns(&out, &present, &["busy"]);
    }

    let parsed: serde_json::Value =
        serde_json::from_str(&run(&["queue", "open", "--json"])).expect("--json parses");
    assert_eq!(escalated_names(&parsed), ["legacy", "recorded"]);
    assert_eq!(parsed["escalated_campaigns"][0]["open_escalation"]["from_event_log"], true);
    assert_eq!(parsed["escalated_campaigns"][1]["open_escalation"]["reason"], RECORDED_REASON);
    assert_eq!(parsed["items"].as_array().expect("items").len(), 3);
    assert_eq!(parsed["items"][0]["care"]["holder"], "foundry");
    assert_eq!(parsed["items"][0]["care"]["next_step"], "Foundry has not looked at this yet.");
    assert_eq!(parsed["decisions"], serde_json::json!([]));
    assert!(parsed.get("decisions_unavailable").is_none(), "the daemon answered: {parsed}");
    let overview: serde_json::Value =
        serde_json::from_str(&run(&["queue", "--json"])).expect("--json parses");
    assert_eq!(escalated_names(&overview), ["legacy", "recorded"]);

    let one = run(&["queue", "open", "--source", "campaign:recorded"]);
    assert_waiting_campaigns(&one, &[("recorded", RECORDED_REASON)], &["legacy", "busy"]);
    let one: serde_json::Value =
        serde_json::from_str(&run(&["queue", "open", "--source", "campaign:recorded", "--json"]))
            .expect("parses");
    assert_eq!(escalated_names(&one), ["recorded"]);
    let other: serde_json::Value =
        serde_json::from_str(&run(&["queue", "open", "--source", "sentinel:nightly", "--json"]))
            .expect("parses");
    assert!(escalated_names(&other).is_empty(), "a sentinel never escalates a campaign");
    assert!(
        !client_campaigns_path(home.path()).exists(),
        "online never touches client files"
    );
}

#[test]
fn offline_queue_open_reads_escalated_campaigns_from_the_store_and_event_log() {
    let home = tempfile::tempdir().expect("client home");
    let ledger = NamedTempFile::new().expect("ledger");
    seeded_ledger().save(ledger.path()).expect("seed ledger");
    let campaigns = client_campaigns_path(home.path());
    std::fs::create_dir_all(campaigns.parent().expect("parent")).expect("foundry home");
    seed_campaigns(&campaigns, &home.path().join(".foundry/events"));
    let before = std::fs::read(&campaigns).expect("read campaigns");

    let output =
        run_foundry(home.path(), ledger.path(), DUMMY_ADDR, &["--offline", "queue", "open"]);
    assert_command_succeeded(&output);
    assert_open_rows(
        &stdout_string(&output),
        &[("legacy", LOGGED_REASON), ("recorded", RECORDED_REASON)],
        &["busy"],
    );

    let json = run_foundry(
        home.path(),
        ledger.path(),
        DUMMY_ADDR,
        &["--offline", "queue", "open", "--json"],
    );
    assert_command_succeeded(&json);
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout_string(&json)).expect("--json parses");
    assert_eq!(escalated_names(&parsed), ["legacy", "recorded"]);
    assert_eq!(
        std::fs::read(&campaigns).expect("read campaigns"),
        before,
        "a read writes nothing"
    );
}
