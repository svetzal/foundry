//! The `foundry queue` commands against the real service, in process.
//!
//! The daemon's work-item ledger is in memory and its events directory is
//! written by the real `EventWriter`, so each command reads through the
//! `ListWorkItems` / `GetWorkItem` / `ListWorkItemEvents` RPCs rather than a
//! stub.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use foundry_cli::daemon::{limit_messages, unreachable_message};
use foundry_cli::origin::operator_origin;
use foundry_cli::proto::{self, WatchRequest, WatchResponse};
use foundry_cli::queue_commands::{
    self, ListPaths, SourceFilter, View, answer_with, cancel_with, list_offline, list_with,
    reconcile_with, resume_with, show_offline, show_with,
};
use foundry_engine::event_writer::EventWriter;
use foundry_sdk::campaign::{Campaign, CampaignStatus, CampaignStore};
use foundry_sdk::event::{Event, EventType};
use foundry_sdk::files::{self, FileProbe as _};
use foundry_sdk::payload::WorkItemEventPayload;
use foundry_sdk::registry::Registry;
use foundry_sdk::sentinel::SentinelStore;
use foundry_sdk::test_support::MemoryDir;
use foundry_sdk::throttle::Throttle;
use foundry_sdk::time::UtcDateTime;
use foundry_sdk::work_item::{
    FollowUp, FollowUpObligation, WorkDisposition, WorkItem, WorkItemKind, WorkItemSpec,
    WorkItemState, WorkItemStore, WorkLane,
};
use support::{
    Client, Daemon, NO_DAEMON, assert_unreachable_leaves_the_client_file_alone, no_projects,
};
use tokio::sync::broadcast;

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

/// A daemon over `ledger`, `events` and `registry` that can reconcile.
fn daemon_over(ledger: &WorkItemStore, events: &[Event], registry: Registry) -> Daemon {
    let home = MemoryDir::new();
    let stores = home.path();
    ledger.save(&stores.join("work-items.json")).expect("seed the daemon ledger");
    write_events(&stores.join("events"), events);
    let reconcile = foundry_blocks::blocks::ReconcileWork::new(
        Arc::new(RwLock::new(registry.clone())),
        stores.join("work-items.json"),
        stores.join("worktrees"),
        stores.join("events"),
        stores.join("reconcile"),
    );
    Daemon::over(home, registry, SentinelStore::default_seed(), vec![Box::new(reconcile)])
}

/// A daemon over a ledger holding one item in every state and an events
/// directory holding the seeded `work_item_*` events.
fn daemon_over_seeded_ledger() -> Daemon {
    daemon_over(&seeded_ledger(), &seeded_events(), no_projects())
}

/// The files `foundry queue --offline` reads.
struct ClientFiles {
    home: MemoryDir,
    work_items: PathBuf,
    campaigns: PathBuf,
    events_dir: PathBuf,
}

impl ClientFiles {
    /// The seeded ledger, with no campaigns and no events.
    fn seeded() -> Self {
        let home = MemoryDir::new();
        let files = Self {
            work_items: home.path().join("work-items.json"),
            campaigns: home.path().join("campaigns.json"),
            events_dir: home.path().join("events"),
            home,
        };
        seeded_ledger().save(&files.work_items).expect("seed the offline ledger");
        files
    }

    fn list(&self, view: View, json: bool) -> anyhow::Result<String> {
        let paths = ListPaths {
            work_items: &self.work_items,
            campaigns: &self.campaigns,
            events_dir: &self.events_dir,
        };
        list_offline(paths, view, json, None, at(10_000))
    }

    fn show(&self, id: &str, json: bool) -> anyhow::Result<String> {
        show_offline(&self.work_items, &self.events_dir, id, json)
    }
}

async fn list(daemon: &mut Daemon, view: View) -> String {
    list_with(&mut daemon.client, view, false, None, at(10_000)).await.unwrap()
}

async fn list_json(daemon: &mut Daemon, view: View) -> serde_json::Value {
    parsed(&list_with(&mut daemon.client, view, true, None, at(10_000)).await.unwrap())
}

async fn show(daemon: &mut Daemon, id: &str) -> String {
    show_with(&mut daemon.client, id, false).await.unwrap()
}

async fn show_json(daemon: &mut Daemon, id: &str) -> serde_json::Value {
    parsed(&show_with(&mut daemon.client, id, true).await.unwrap())
}

fn parsed(json: &str) -> serde_json::Value {
    serde_json::from_str(json).expect("--json output must parse")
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
fn write_events(events_dir: &Path, events: &[Event]) {
    let writer = EventWriter::new(events_dir);
    for event in events {
        writer.write(event).expect("EventWriter writes the event");
    }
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

// ── online reads ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn online_queue_prints_every_seeded_id_under_the_correct_group_heading() {
    let mut daemon = daemon_over_seeded_ledger();
    let out = list(&mut daemon, View::Overview).await;

    assert_ids_under(&out, "Running", &["wi_running"]);
    assert_ids_under(&out, "Queued", &["wi_submitted", "wi_queued"]);
    assert_ids_under(&out, "Foundry is on it", &["wi_preserved", "wi_needs", "wi_failed"]);
    assert_ids_under(&out, "Settled (last 20)", &["wi_landed", "wi_cancelled"]);
}

#[tokio::test]
async fn online_queue_json_parses_and_carries_the_same_ids_and_states() {
    let mut daemon = daemon_over_seeded_ledger();
    let parsed = list_json(&mut daemon, View::Overview).await;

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

#[tokio::test]
async fn online_queue_show_prints_the_items_record_and_settlement_fields() {
    let mut daemon = daemon_over_seeded_ledger();
    let out = show(&mut daemon, "wi_preserved").await;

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

#[tokio::test]
async fn online_queue_show_of_an_unsettled_item_omits_every_settlement_field() {
    let mut daemon = daemon_over_seeded_ledger();
    let out = show(&mut daemon, "wi_running").await;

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

#[tokio::test]
async fn online_queue_show_json_carries_the_settlement_fields_for_one_id() {
    let mut daemon = daemon_over_seeded_ledger();
    let parsed = show_json(&mut daemon, "wi_preserved").await;

    assert_eq!(parsed["id"], serde_json::json!("wi_preserved"));
    assert_eq!(parsed["state"], serde_json::json!("preserved"));
    assert_eq!(parsed["verdict"], serde_json::json!("remainder"));
    assert_eq!(parsed["worktree_removed"], serde_json::json!(false));
    assert!(
        parsed.as_object().expect("object").get("landed_commit").is_none(),
        "an unrecorded field must stay absent: {parsed}"
    );
}

#[tokio::test]
async fn online_queue_show_of_a_missing_id_fails_with_a_not_found_message() {
    let mut daemon = daemon_over_seeded_ledger();
    let error = show_with(&mut daemon.client, "wi_missing", false).await.unwrap_err();
    assert_eq!(error.to_string(), "work item 'wi_missing' not found");
}

#[tokio::test]
async fn online_queue_open_omits_running_and_landed_ids() {
    let mut daemon = daemon_over_seeded_ledger();
    let out = list(&mut daemon, View::Open).await;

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

#[tokio::test]
async fn online_queue_open_reads_a_ledger_over_tonics_default_message_limit() {
    let daemon = daemon_over(&large_ledger(), &[], no_projects());
    let limit = foundry_sdk::grpc::DEFAULT_MAX_MESSAGE_BYTES;
    let mut client = limit_messages(daemon.client, limit);

    let output = list_with(&mut client, View::Open, true, None, at(10_000)).await.unwrap();

    assert!(output.len() > 4 * 1024 * 1024, "the response must exceed 4 MiB");
    let items = &parsed(&output)["items"];
    assert_eq!(items.as_array().expect("an items array").len(), LARGE_LEDGER_ITEMS);
}

#[tokio::test]
async fn a_lower_client_message_limit_refuses_the_response_and_names_the_variable() {
    let daemon = daemon_over(&large_ledger(), &[], no_projects());
    let mut client = limit_messages(daemon.client, 1024 * 1024);

    let error = list_with(&mut client, View::Open, false, None, at(10_000))
        .await
        .expect_err("a 1 MiB limit must refuse a 6 MiB response")
        .to_string();

    assert!(error.contains("message length too large"), "{error}");
    assert!(error.contains("FOUNDRY_GRPC_MAX_MESSAGE_MIB"), "{error}");
}

// ── online with no daemon listening ───────────────────────────────────────────

/// `foundry queue` in `view`, with every client-side path set to `path`.
async fn list_without_a_daemon(
    path: &Path,
    view: View,
    json: bool,
    source: Option<&str>,
) -> anyhow::Result<()> {
    let paths = ListPaths {
        work_items: path,
        campaigns: path,
        events_dir: path,
    };
    queue_commands::list(paths, NO_DAEMON, false, view, json, source).await
}

#[tokio::test]
async fn online_reads_without_a_daemon_name_their_offline_form_and_leave_the_client_file_alone() {
    for json in [false, true] {
        assert_unreachable_leaves_the_client_file_alone("foundry queue --offline", async |path| {
            list_without_a_daemon(path, View::Overview, json, None).await
        })
        .await;
    }
    assert_unreachable_leaves_the_client_file_alone("foundry queue open --offline", async |path| {
        list_without_a_daemon(path, View::Open, false, None).await
    })
    .await;
    assert_unreachable_leaves_the_client_file_alone(
        "foundry queue open --source campaign:tidy --offline",
        async |path| list_without_a_daemon(path, View::Open, false, Some("campaign:tidy")).await,
    )
    .await;
    assert_unreachable_leaves_the_client_file_alone(
        "foundry queue show wi_running --offline",
        async |path| queue_commands::show(path, path, NO_DAEMON, false, "wi_running", false).await,
    )
    .await;
}

// ── offline recovery ──────────────────────────────────────────────────────────

#[test]
fn offline_queue_renders_the_same_groups_by_id_without_any_daemon() {
    let out = ClientFiles::seeded().list(View::Overview, false).unwrap();

    assert_ids_under(&out, "Running", &["wi_running"]);
    assert_ids_under(&out, "Queued", &["wi_submitted", "wi_queued"]);
    assert_ids_under(&out, "Stopped", &["wi_preserved", "wi_needs", "wi_failed"]);
    assert_ids_under(&out, "Settled (last 20)", &["wi_landed", "wi_cancelled"]);
}

#[test]
fn offline_show_and_open_work_without_any_daemon() {
    let client = ClientFiles::seeded();
    assert!(client.show("wi_preserved", false).unwrap().contains("Worktree removed: no"));

    let out = client.list(View::Open, false).unwrap();
    assert!(out.contains("wi_failed"));
    assert!(!out.contains("wi_running"));
}

#[test]
fn offline_over_a_missing_path_renders_empty_groups_and_exits_zero() {
    let mut client = ClientFiles::seeded();
    client.work_items = client.home.path().join("absent/work-items.json");

    let out = client.list(View::Overview, false).unwrap();

    assert_eq!(out.matches("  (none)").count(), 4, "all four groups empty:\n{out}");
    assert!(!client.work_items.present(), "a read must not create the ledger");
}

#[test]
fn offline_over_a_malformed_file_exits_non_zero_with_the_parse_error() {
    let client = ClientFiles::seeded();
    files::write(&client.work_items, b"{ not json").expect("write a malformed ledger");

    let error = client.list(View::Overview, false).expect_err("a malformed ledger is an error");

    let error = format!("{error:?}");
    assert!(error.contains("could not read the work-item ledger"), "got: {error}");
    assert!(error.contains("malformed JSON"), "the parse error must be named: {error}");
}

// ── item events (queue show) ──────────────────────────────────────────────────

// ── item events (queue show) ──────────────────────────────────────────────────

#[tokio::test]
async fn online_queue_show_lists_the_items_own_events_in_order() {
    let mut daemon = daemon_over_seeded_ledger();
    let out = show(&mut daemon, "wi_preserved").await;

    assert!(out.starts_with("Id:               wi_preserved\n"), "record first:\n{out}");
    assert_event_lines(&out, &preserved_events_in_order());
    let other = &seeded_events()[1];
    assert!(
        !out.contains(&other.id),
        "another item's event on the same trace leaked:\n{out}"
    );
}

#[tokio::test]
async fn online_queue_show_of_an_item_with_no_events_says_so() {
    let mut daemon = daemon_over_seeded_ledger();
    let out = show(&mut daemon, "wi_landed").await;
    assert_eq!(event_lines(&out), vec!["  (no events)".to_string()]);
}

#[tokio::test]
async fn online_queue_show_json_adds_events_beside_the_unchanged_record_keys() {
    let mut daemon = daemon_over_seeded_ledger();
    let parsed = show_json(&mut daemon, "wi_preserved").await;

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

#[test]
fn offline_queue_show_lists_the_same_events_in_the_same_order_from_files_alone() {
    let client = ClientFiles::seeded();
    write_events(&client.events_dir, &seeded_events());

    let human = client.show("wi_preserved", false).unwrap();
    assert_event_lines(&human, &preserved_events_in_order());

    let json = parsed(&client.show("wi_preserved", true).unwrap());
    assert_eq!(json_event_ids_and_types(&json), ids_and_types(&preserved_events_in_order()));
}

#[test]
fn offline_queue_show_with_a_missing_events_dir_prints_no_events_and_creates_nothing() {
    let client = ClientFiles::seeded();
    let out = client.show("wi_preserved", false).unwrap();
    assert_eq!(event_lines(&out), vec!["  (no events)".to_string()]);
    assert!(!client.events_dir.present(), "a read must not create the events directory");
}

// ── owner controls ────────────────────────────────────────────────────────────

async fn mutate(
    client: &mut Client,
    close: bool,
    id: &str,
    reason: &str,
    origin: &str,
) -> Result<proto::WorkItem, tonic::Status> {
    use proto::{CancelWorkItemRequest, CloseWorkItemRequest};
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

fn log_bytes(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    if !dir.present() {
        return vec![];
    }
    let mut files: Vec<_> = files::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
    files.sort();
    files
        .into_iter()
        .map(|p| {
            let bytes = files::read(&p).unwrap();
            (p, bytes)
        })
        .collect()
}

/// Everything the daemon broadcasts from now on.
///
/// The daemon broadcasts an event before it answers the request that caused
/// it, so once the answer is in, an empty receiver means no event.
fn broadcasts(daemon: &Daemon) -> broadcast::Receiver<Event> {
    daemon.ctx.event_tx.subscribe()
}

fn assert_no_broadcast(events: &mut broadcast::Receiver<Event>) {
    let event = events.try_recv();
    assert!(matches!(event, Err(broadcast::error::TryRecvError::Empty)), "{event:?}");
}

#[tokio::test]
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
    let mut target = seeded_ledger().find("wi_preserved").unwrap().clone();
    target.state = state;
    let mut sibling = target.clone();
    sibling.id = "wi_same_project_and_trace".to_string();
    let store = WorkItemStore {
        version: 1,
        items: vec![target.clone(), sibling.clone()],
    };
    let prior = lifecycle_event(&target.id, EventType::WorkItemSettled, state, 5_000);
    let mut daemon = daemon_over(&store, std::slice::from_ref(&prior), no_projects());
    let ledger = daemon.path("work-items.json");
    let events = daemon.path("events");
    let history = log_bytes(&events);
    let bytes = files::read(&ledger).unwrap();
    let mut broadcasts = broadcasts(&daemon);
    let mut watch = daemon
        .client
        .watch(WatchRequest {
            project: String::new(),
        })
        .await
        .unwrap()
        .into_inner();
    let result = mutate(
        &mut daemon.client,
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
        assert_eq!(files::read(&ledger).unwrap(), bytes);
        assert_eq!(log_bytes(&events), history);
        assert_no_broadcast(&mut broadcasts);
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
    let cancelled = broadcasts.try_recv().unwrap();
    assert_eq!(cancelled.event_type, EventType::WorkItemCancelled);
    assert_no_broadcast(&mut broadcasts);
}

async fn assert_cancelled_evidence(
    response: proto::WorkItem,
    subjects: (&WorkItem, &WorkItem),
    paths: (&Path, &Path),
    history: &[(PathBuf, Vec<u8>)],
    prior: &Event,
    watch: &mut tonic::Streaming<WatchResponse>,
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
    let watched = watch.message().await.unwrap().unwrap();
    assert_eq!(watched.event_type, "work_item_cancelled");
    assert_eq!(watched.project, target.project);
    assert_eq!(watched.trace_id, target.trace_id.clone().unwrap());
    let payload: serde_json::Value = serde_json::from_str(&watched.payload_json).unwrap();
    assert_eq!(
        payload,
        serde_json::to_value(WorkItemEventPayload::from_item(cancelled)).unwrap()
    );
    for (path, prior_bytes) in history {
        assert!(files::read(path).unwrap().starts_with(prior_bytes));
    }
    let records = foundry_sdk::work_item_events::read_work_item_events(events, &target.id).unwrap();
    assert_eq!(records[0].event_id, prior.id);
    assert_eq!(records[0].payload.state, target.state);
    assert_eq!(records[1].event_id, watched.event_id);
    assert_eq!(records[1].event_type, EventType::WorkItemCancelled);
    assert_eq!(records[1].trace_id, target.trace_id);
    assert_eq!(serde_json::to_value(&records[1].payload).unwrap(), payload);
    assert_eq!(records.len(), 2);
}

#[tokio::test]
async fn owner_control_faults_leave_ledger_and_event_bytes_untouched() {
    let mut daemon = daemon_over_seeded_ledger();
    let mut broadcasts = broadcasts(&daemon);
    let ledger = daemon.path("work-items.json");
    let events = daemon.path("events");
    let history = log_bytes(&events);
    let original = files::read(&ledger).unwrap();
    for close in [true, false] {
        for (id, reason, origin, code) in [
            ("wi_missing", "reason", "host ops", tonic::Code::NotFound),
            (" ", "reason", "host ops", tonic::Code::InvalidArgument),
            ("wi_preserved", "reason", " \n", tonic::Code::InvalidArgument),
        ] {
            assert_eq!(
                mutate(&mut daemon.client, close, id, reason, origin).await.unwrap_err().code(),
                code
            );
            assert_eq!(files::read(&ledger).unwrap(), original);
            assert_eq!(log_bytes(&events), history);
        }
    }
    for reason in ["", " \n\t"] {
        assert_eq!(
            mutate(&mut daemon.client, true, "wi_preserved", reason, "host ops")
                .await
                .unwrap_err()
                .code(),
            tonic::Code::InvalidArgument
        );
        assert_eq!(files::read(&ledger).unwrap(), original);
        assert_eq!(log_bytes(&events), history);
    }
    daemon.home.refuse_writes(daemon.home.path());
    for (close, id) in [(true, "wi_preserved"), (false, "wi_submitted")] {
        assert_eq!(
            mutate(&mut daemon.client, close, id, "reason", "host ops")
                .await
                .unwrap_err()
                .code(),
            tonic::Code::Internal
        );
        assert_eq!(files::read(&ledger).unwrap(), original);
        assert_eq!(log_bytes(&events), history);
    }
    daemon.home.accept_writes(daemon.home.path());
    files::write(&ledger, b"malformed ledger").unwrap();
    for close in [true, false] {
        assert_eq!(
            mutate(&mut daemon.client, close, "wi_preserved", "reason", "host ops")
                .await
                .unwrap_err()
                .code(),
            tonic::Code::FailedPrecondition
        );
        assert_eq!(files::read(&ledger).unwrap(), b"malformed ledger");
        assert_eq!(log_bytes(&events), history);
    }
    assert_no_broadcast(&mut broadcasts);
}

#[tokio::test]
async fn concurrent_owner_controls_settle_once_and_keep_unrelated_writes() {
    let daemon = daemon_over_seeded_ledger();
    let ledger = daemon.path("work-items.json");
    let before = WorkItemStore::load(&ledger).unwrap();
    let mut one = daemon.client.clone();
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
    let after = WorkItemStore::load(&ledger).unwrap();
    assert_eq!(after.find("wi_preserved").unwrap().reason, winner.reason);
    assert_eq!(after.find("wi_submitted").unwrap().state, WorkItemState::Cancelled);
    for item in before.items.iter().filter(|i| i.id != "wi_preserved" && i.id != "wi_submitted") {
        assert_eq!(after.find(&item.id), Some(item));
    }
    let events = daemon.path("events");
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

#[tokio::test]
async fn close_refuses_typed_results_until_their_root_cleanup_finishes() {
    let mut daemon = daemon_over_seeded_ledger();
    let ledger = daemon.path("work-items.json");
    let events = daemon.path("events");
    for (id, result_state) in [
        ("wi_preserved", WorkItemState::Preserved),
        ("wi_failed", WorkItemState::Failed),
        ("wi_needs", WorkItemState::NeedsDecision),
    ] {
        let mut store = WorkItemStore::load(&ledger).unwrap();
        let owner = store.find_mut(id).unwrap();
        owner.state = result_state;
        owner.started_root = Some(Event::new(
            EventType::ExecutionRequested,
            owner.project.clone(),
            Throttle::Full,
            serde_json::json!({"workflow":"task"}),
        ));
        owner.execution_completed = false;
        store.save(&ledger).unwrap();
        let before = files::read(&ledger).unwrap();
        let history = log_bytes(&events);
        let error = mutate(&mut daemon.client, true, id, "stop", "owner").await.unwrap_err();
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        assert_eq!(files::read(&ledger).unwrap(), before);
        assert_eq!(log_bytes(&events), history);

        let mut store = WorkItemStore::load(&ledger).unwrap();
        store.find_mut(id).unwrap().execution_completed = true;
        store.save(&ledger).unwrap();
        assert_eq!(
            mutate(&mut daemon.client, true, id, "stop", "owner").await.unwrap().state,
            "cancelled"
        );
    }
}

#[tokio::test]
async fn owner_controls_forward_origin_and_print_what_was_settled() {
    let mut daemon = daemon_over_seeded_ledger();
    let origin = operator_origin(Some("workbench"), Some("desk note"));

    for (id, reason, stored_reason) in [
        ("wi_preserved", Some("owner reviewed"), "owner reviewed"),
        ("wi_submitted", None, "cancelled by operator"),
    ] {
        let output = cancel_with(&mut daemon.client, id, reason, origin.clone()).await.unwrap();
        assert!(output.contains(id), "{output}");

        let store = WorkItemStore::load(&daemon.path("work-items.json")).unwrap();
        let item = store.find(id).unwrap();
        assert_eq!(item.operator_action.as_ref().unwrap().origin, "host workbench: desk note");
        assert_eq!(item.origin, "integration-test");
        assert_eq!(item.state, WorkItemState::Cancelled);
        assert_eq!(item.reason, stored_reason);
        let events =
            foundry_sdk::work_item_events::read_work_item_events(&daemon.path("events"), id)
                .unwrap();
        let cancelled =
            events.iter().find(|e| e.event_type == EventType::WorkItemCancelled).unwrap();
        assert_eq!(cancelled.payload.item_id, id);
        assert_eq!(cancelled.payload.operator_action.as_ref().unwrap().origin, origin);
    }

    let record = show_json(&mut daemon, "wi_preserved").await;
    assert_eq!(record["id"], "wi_preserved");
    assert_eq!(record["operator_action"]["origin"], origin);
    assert_eq!(record["operator_action"]["previous_reason"], "reason for wi_preserved");
    assert_eq!(record["preservation_ref"], "foundry/majors/serde");
    assert_eq!(record["worktree_removed"], false);
}

#[tokio::test]
async fn a_refused_owner_control_says_why_and_changes_nothing() {
    let mut daemon = daemon_over_seeded_ledger();
    let ledger = daemon.path("work-items.json");
    let events = daemon.path("events");
    let before = (files::read(&ledger).unwrap(), log_bytes(&events));

    for (id, reason, expected) in [
        (
            "wi_running",
            Some("stop"),
            "The system is not in a state required for the operation's execution",
        ),
        ("wi_missing", None, "Some requested entity was not found"),
        ("wi_failed", Some(" "), "Client specified an invalid argument"),
    ] {
        let error = cancel_with(&mut daemon.client, id, reason, "host ops".into())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(expected), "{error}");
        assert_eq!((files::read(&ledger).unwrap(), log_bytes(&events)), before);
    }
}

/// Every control that has no offline form, called with `offline`.
async fn daemon_only_controls(offline: bool) -> Vec<(&'static str, String)> {
    use queue_commands::{answer, cancel_item, hold_or_release_item, reconcile, resume_item};
    let error = |result: anyhow::Result<()>| result.expect_err("no daemon answers").to_string();
    vec![
        ("close", error(cancel_item(NO_DAEMON, offline, "wi", Some("stop"), None).await)),
        ("cancel", error(cancel_item(NO_DAEMON, offline, "wi", None, None).await)),
        ("answer", error(answer(NO_DAEMON, offline, "ex1", Some("close"), None).await)),
        ("resume", error(resume_item(NO_DAEMON, offline, "wi", None, &[], None).await)),
        ("hold", error(hold_or_release_item(NO_DAEMON, offline, "wi", None, false).await)),
        (
            "release",
            error(hold_or_release_item(NO_DAEMON, offline, "wi", None, true).await),
        ),
        ("reconcile", error(reconcile(NO_DAEMON, offline, false).await)),
    ]
}

#[tokio::test]
async fn owner_controls_need_the_daemon_and_have_no_offline_form() {
    for (command, error) in daemon_only_controls(false).await {
        assert_eq!(error, unreachable_message(NO_DAEMON, None), "{command}");
    }
    for (command, error) in daemon_only_controls(true).await {
        assert!(error.contains("--offline is not supported"), "{command}: {error}");
    }
}

#[tokio::test]
async fn queue_answer_records_one_answer_to_the_question_queue_open_prints() {
    let mut daemon = daemon_over_seeded_ledger();
    let journal = daemon.path("executive.json");
    let asked = serde_json::json!({"investigations":[{"view":{
        "id":"ex1","project":"alpha","origin":"standing","kind":"repair",
        "state":"needs_attention","title":"A release failed in alpha",
        "updates":[{"at":"2026-10-18T11:00:00+00:00","detail":"Start it again?"}],
        "question":{"text":"Start it again?","options":[
            {"id":"repeat","label":"Start it again","effect":"Start it now."},
            {"id":"close","label":"Close it","effect":"Close the failed work.","recommended":true}
        ]}
    }}]});
    files::write(&journal, asked.to_string()).unwrap();

    let shown = list(&mut daemon, View::Open).await;
    let next = "foundry queue answer ex1 --option close";
    assert!(shown.contains(&format!("next: {next}\n")), "{shown}");
    assert!(shown.contains("close   Close it (recommended)\n"), "{shown}");

    let before = files::read(&journal).unwrap();
    for (id, option, expected) in [
        ("ex1", "retry", "it offers: repeat, close"),
        ("ex9", "close", "question 'ex9' not found"),
    ] {
        let refused = answer_with(&mut daemon.client, id, Some(option), None)
            .await
            .unwrap_err()
            .to_string();
        assert!(refused.contains(expected), "{refused}");
    }
    assert_eq!(files::read(&journal).unwrap(), before, "a refused answer changes nothing");

    let answered = answer_with(&mut daemon.client, "ex1", Some("close"), None).await.unwrap();
    assert!(
        answered.starts_with("Answered: Start it again?\nClose it: Close the failed work.\n"),
        "{answered}"
    );
    let recorded = files::read(&journal).unwrap();
    let parsed: serde_json::Value = serde_json::from_slice(&recorded).unwrap();
    let record = &parsed["investigations"][0];
    assert_eq!(record["answer"]["option_id"], "close");
    assert_eq!(record["replies"].as_object().unwrap().len(), 1);

    let again = answer_with(&mut daemon.client, "ex1", Some("close"), None).await.unwrap();
    assert!(again.starts_with("Already answered: A release failed in alpha\n"), "{again}");
    let other = answer_with(&mut daemon.client, "ex1", Some("repeat"), None).await;
    assert!(other.is_err(), "another answer comes too late");
    assert_eq!(files::read(&journal).unwrap(), recorded, "one answer is recorded");
}

/// A registry whose project `beta` is checked out at `repo`.
fn beta_at(repo: &Path) -> Registry {
    serde_json::from_value(serde_json::json!({
        "version":2, "projects":[{"name":"beta", "path":repo, "stack":"rust",
            "agent":"claude", "repo":"", "branch":"main"}]
    }))
    .unwrap()
}

/// Resume `parent` and check the continuation the daemon queued: a new item
/// for the same work, with the operator's origin, and every other record as it
/// was. Returns the continuation as `queue show --json` prints it.
async fn resume_and_check(daemon: &mut Daemon, parent: &WorkItem) -> serde_json::Value {
    let ledger = daemon.path("work-items.json");
    let before = WorkItemStore::load(&ledger).unwrap();
    let origin = operator_origin(Some("workbench"), Some("finish from desk"));

    let output = resume_with(&mut daemon.client, &parent.id, origin, &[], None).await.unwrap();

    assert!(output.contains(&parent.id), "{output}");
    let after = WorkItemStore::load(&ledger).unwrap();
    for item in &before.items {
        assert_eq!(after.find(&item.id), Some(item));
    }
    let children: Vec<_> =
        after.items.iter().filter(|item| before.find(&item.id).is_none()).collect();
    let [child] = children[..] else {
        panic!("one continuation, not {children:?}");
    };
    assert_eq!(child.project, parent.project);
    assert_eq!(child.objective, parent.objective);
    assert_eq!(child.origin, parent.origin);
    assert_eq!(
        child.operator_action.as_ref().unwrap().origin,
        "host workbench: finish from desk"
    );
    show_json(daemon, &child.id).await
}

#[tokio::test]
async fn resume_links_exact_parent_and_forwards_context() {
    let mut store = seeded_ledger();
    let parent = store.find_mut("wi_needs").unwrap();
    parent.kind = WorkItemKind::FollowUp;
    parent.project = "beta".to_string();
    parent.follow_up = Some(FollowUp {
        of: "wi_landed".to_string(),
        commit: None,
        obligation: FollowUpObligation::Remainder {
            gaps: vec!["finish the docs".to_string()],
        },
    });
    let parent = parent.clone();
    let mut daemon = daemon_over(&store, &[], beta_at(Path::new("/srv/beta")));

    let child = resume_and_check(&mut daemon, &parent).await;

    assert_eq!(child["continues"], serde_json::json!([parent.id]));
    for (id, expected) in [
        ("wi_running", "The system is not in a state"),
        ("wi_absent", "Some requested entity was not found"),
        (" ", "Client specified an invalid argument"),
    ] {
        let error = resume_with(&mut daemon.client, id, "host ops".into(), &[], None)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(expected), "{error}");
    }
}

/// Preserved work starts from its preservation ref, which only Git can say is
/// still usable.
#[tokio::test]
#[ignore = "integration: git"]
async fn resume_of_preserved_work_checks_its_ref_with_git() {
    let repo = tempfile::tempdir().unwrap();
    for args in [
        vec!["init", "-b", "main"],
        vec!["config", "user.email", "test@example.com"],
        vec!["config", "user.name", "Test"],
        vec!["commit", "--allow-empty", "-m", "base"],
    ] {
        let git = std::process::Command::new("git").current_dir(repo.path()).args(args).output();
        assert!(git.unwrap().status.success());
    }
    let mut store = seeded_ledger();
    let parent = store.find_mut("wi_preserved").unwrap();
    parent.disposition.as_mut().unwrap().preservation_ref = Some("main".to_string());
    let parent = parent.clone();
    let mut daemon = daemon_over(&store, &[], beta_at(repo.path()));

    let child = resume_and_check(&mut daemon, &parent).await;

    assert_eq!(child["resumes"], parent.id);
}

/// `SettleWorkItem` decides supersession in `foundry-blocks`; this is what the
/// owner reads afterwards.
#[tokio::test]
async fn queue_show_and_json_read_automatic_supersession_from_daemon_ledger() {
    let commit = "9f3c2e1".repeat(6);
    let reason = format!("superseded by {commit}");
    let mut store = seeded_ledger();
    let parent = store.find_mut("wi_preserved").unwrap();
    parent.disposition.as_mut().unwrap().landed_commit = Some(commit.clone());
    parent.settle_landed(&reason, at(7_000));
    let mut settled =
        lifecycle_event(&parent.id, EventType::WorkItemSettled, WorkItemState::Landed, 7_000);
    settled.payload = Event::serialize_payload(&WorkItemEventPayload::from_item(parent)).unwrap();
    let mut daemon = daemon_over(&store, &[settled], no_projects());

    let human = show(&mut daemon, "wi_preserved").await;
    assert!(human.contains(&reason));
    assert!(
        human
            .lines()
            .any(|line| line.starts_with("Landed commit:") && line.ends_with(&commit))
    );
    let json = show_json(&mut daemon, "wi_preserved").await;
    assert_eq!(json["id"], "wi_preserved");
    assert_eq!(json["state"], "landed");
    assert_eq!(json["reason"], reason);
    assert_eq!(json["landed_commit"], commit);
    assert_eq!(json["preservation_ref"], "foundry/majors/serde");
    assert_eq!(json["events"][0]["reason"], reason);
}

#[tokio::test]
async fn reconcile_prints_the_report_of_this_daemon_invocation() {
    let mut daemon = daemon_over(&WorkItemStore::default(), &[], no_projects());

    let markdown = reconcile_with(&mut daemon.client, false).await.unwrap();

    let [(_, report)] = &log_bytes(&daemon.path("reconcile"))[..] else {
        panic!("one report file");
    };
    assert_eq!(markdown.as_bytes(), report);
    assert!(markdown.contains(
        "Settled: 0; orphan worktrees: 0; orphan branches: 0; broken items: 0; unresolved: 0"
    ));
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
fn seed_campaigns(path: &Path, events_dir: &Path) {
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

#[tokio::test]
async fn online_queue_open_lists_escalated_campaigns_beside_the_open_items() {
    let mut daemon = daemon_over(&seeded_ledger(), &[], no_projects());
    seed_campaigns(&daemon.path("campaigns.json"), &daemon.path("events"));

    let present = [("legacy", LOGGED_REASON), ("recorded", RECORDED_REASON)];
    for view in [View::Open, View::Overview] {
        let out = list(&mut daemon, view).await;
        assert_ids_under(&out, "Foundry is on it", &["wi_preserved", "wi_needs", "wi_failed"]);
        assert_waiting_campaigns(&out, &present, &["busy"]);
    }

    let open = list_json(&mut daemon, View::Open).await;
    assert_eq!(escalated_names(&open), ["legacy", "recorded"]);
    assert_eq!(open["escalated_campaigns"][0]["open_escalation"]["from_event_log"], true);
    assert_eq!(open["escalated_campaigns"][1]["open_escalation"]["reason"], RECORDED_REASON);
    assert_eq!(open["items"].as_array().expect("items").len(), 3);
    assert_eq!(open["items"][0]["care"]["holder"], "foundry");
    assert_eq!(open["items"][0]["care"]["next_step"], "Foundry has not looked at this yet.");
    assert_eq!(open["decisions"], serde_json::json!([]));
    assert!(open.get("decisions_unavailable").is_none(), "the daemon answered: {open}");
    let overview = list_json(&mut daemon, View::Overview).await;
    assert_eq!(escalated_names(&overview), ["legacy", "recorded"]);

    let one = list_from(&mut daemon, "campaign:recorded", false).await;
    assert_waiting_campaigns(&one, &[("recorded", RECORDED_REASON)], &["legacy", "busy"]);
    let one = parsed(&list_from(&mut daemon, "campaign:recorded", true).await);
    assert_eq!(escalated_names(&one), ["recorded"]);
    let other = parsed(&list_from(&mut daemon, "sentinel:nightly", true).await);
    assert!(escalated_names(&other).is_empty(), "a sentinel never escalates a campaign");
}

/// `foundry queue open --source <source>`.
async fn list_from(daemon: &mut Daemon, source: &str, json: bool) -> String {
    let source = SourceFilter::parse(source).unwrap();
    list_with(&mut daemon.client, View::Open, json, Some(&source), at(10_000))
        .await
        .unwrap()
}

#[test]
fn offline_queue_open_reads_escalated_campaigns_from_the_store_and_event_log() {
    let client = ClientFiles::seeded();
    seed_campaigns(&client.campaigns, &client.events_dir);
    let before = files::read(&client.campaigns).expect("read campaigns");

    assert_open_rows(
        &client.list(View::Open, false).unwrap(),
        &[("legacy", LOGGED_REASON), ("recorded", RECORDED_REASON)],
        &["busy"],
    );
    let json = parsed(&client.list(View::Open, true).unwrap());
    assert_eq!(escalated_names(&json), ["legacy", "recorded"]);
    assert_eq!(
        files::read(&client.campaigns).expect("read campaigns"),
        before,
        "a read writes nothing"
    );
}
