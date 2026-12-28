//! `foundry run` against the real service, admission and pacing scheduler, in
//! process: when the command ends, and what the daemon records.
//!
//! The clock is paused, so it moves only while every task is idle. A wait that
//! times out therefore proves that the command had nothing left to do, and a
//! wait for the daemon cannot race the work it waits for.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::sync::{Arc, RwLock};
use std::time::Duration;

use foundry_blocks::blocks::{RouteProjectWorkflow, ValidateProject};
use foundry_blocks::shell::CommandResult;
use foundry_cli::proto::{CancelWorkItemRequest, PausePacingRequest, WorkSource};
use foundry_cli::workflow_commands::run_with;
use foundry_sdk::event::{Event, EventType};
use foundry_sdk::gateway::fakes::FakeShellGateway;
use foundry_sdk::pacing::PacingPaths;
use foundry_sdk::registry::Registry;
use foundry_sdk::sentinel::SentinelStore;
use foundry_sdk::task_block::{BlockFuture, BlockKind, TaskBlock, TaskBlockResult};
use foundry_sdk::test_support::MemoryDir;
use foundry_sdk::work_item::WorkItemStore;
use foundryd::pacing::PacingScheduler;
use support::Client;
use tokio::sync::Notify;

struct Summary {
    started: Arc<Notify>,
    release: Arc<Notify>,
}
impl TaskBlock for Summary {
    fn name(&self) -> &'static str {
        "Controlled summary observer"
    }
    fn kind(&self) -> BlockKind {
        BlockKind::Observer
    }
    fn sinks_on(&self) -> &[EventType] {
        &[EventType::MaintenanceSummaryRequested]
    }
    fn execute(&self, _: &Event) -> BlockFuture<'_> {
        Box::pin(async move {
            self.started.notify_one();
            self.release.notified().await;
            Ok(TaskBlockResult::success("summary completed", vec![]))
        })
    }
}

struct Daemon {
    inner: support::Daemon,
    started: Arc<Notify>,
    release: Arc<Notify>,
}

/// A checkout on `main`, clean and level with its remote.
fn synced_checkout() -> Arc<FakeShellGateway> {
    FakeShellGateway::answering(|call| {
        let stdout = match call.args().first() {
            Some(&"rev-parse") => "main\n",
            Some(&"rev-list") => "0\t0\n",
            _ => "",
        };
        Ok(CommandResult {
            stdout: stdout.to_string(),
            stderr: String::new(),
            exit_code: 0,
            success: true,
        })
    })
}

/// A daemon with one project that has no actions enabled, and its scheduler.
fn daemon() -> Daemon {
    let home = MemoryDir::new();
    let checkout = home.path().join("project");
    foundry_sdk::files::create_dir(&checkout).unwrap();
    let registry: Registry = serde_json::from_value(serde_json::json!({
        "version": 2, "projects": [{"name": "sample", "path": checkout, "stack": "rust",
            "agent": "codex", "repo": "", "branch": "main", "actions": {}}]
    }))
    .unwrap();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let blocks: Vec<Box<dyn TaskBlock>> = vec![
        Box::new(ValidateProject::with_gateways(
            Arc::new(RwLock::new(registry.clone())),
            synced_checkout(),
        )),
        Box::new(RouteProjectWorkflow),
        Box::new(Summary {
            started: started.clone(),
            release: release.clone(),
        }),
    ];
    let inner = support::Daemon::over(home, registry, SentinelStore::default_seed(), blocks);
    let pacing = PacingPaths {
        limits: inner.path("pacing.json"),
        state: inner.path("pacing-state.json"),
    };
    let wake = inner.ctx.engine.admission_wake().unwrap();
    tokio::spawn(
        PacingScheduler::new(inner.ctx.clone(), inner.path("work-items.json"), pacing, wake).run(),
    );
    Daemon {
        inner,
        started,
        release,
    }
}

fn operator() -> WorkSource {
    WorkSource {
        kind: "operator".to_string(),
        r#ref: "workbench".to_string(),
        cycle: None,
    }
}

async fn run(mut client: Client, project: Option<&str>, out: &mut String) -> anyhow::Result<()> {
    let project = project.map(str::to_string);
    run_with(&mut client, project, "full", operator(), &mut |text| out.push_str(text)).await
}

fn events(daemon: &Daemon) -> Vec<Event> {
    foundry_blocks::blocks::triage_core::read_events_jsonl(
        &daemon.inner.path("events"),
        foundry_sdk::time::UtcDateTime::now() - foundry_sdk::time::days(1),
    )
}

#[tokio::test(start_paused = true)]
async fn project_without_actions_completes_the_cli_and_records_its_correlated_terminal() {
    let daemon = daemon();
    let mut out = String::new();
    run(daemon.inner.client.clone(), Some("sample"), &mut out).await.unwrap();

    assert!(out.starts_with("Triggered maintenance run for sample\nEvent: evt_"), "{out}");
    let logged = events(&daemon);
    let root = logged
        .iter()
        .find(|event| {
            event.event_type == EventType::ProjectRunStarted
                && event.payload.get("admitted_work_item_id").is_none()
        })
        .unwrap();
    let terminals: Vec<_> = logged
        .iter()
        .filter(|event| {
            event.event_type == EventType::ProjectRunCompleted
                && event.payload_str("root_event_id") == Some(&root.id)
        })
        .collect();
    assert_eq!(terminals.len(), 1);
    assert_eq!(terminals[0].trace_id, root.trace_id);
    assert_eq!(terminals[0].source, root.source);
    assert_eq!(terminals[0].causation_id.as_deref(), Some(root.id.as_str()));
}

#[tokio::test(start_paused = true)]
async fn system_cli_waits_for_the_final_notification_on_its_separate_summary_trace() {
    let daemon = daemon();
    let mut out = String::new();
    let command = run(daemon.inner.client.clone(), None, &mut out);
    tokio::pin!(command);
    tokio::select! {
        ended = &mut command => panic!("the summary has not run yet: {ended:?}"),
        () = daemon.started.notified() => {}
    }
    assert!(
        tokio::time::timeout(Duration::from_secs(60), &mut command).await.is_err(),
        "CLI must wait for summary completion"
    );
    daemon.release.notify_one();
    command.await.unwrap();

    let logged = events(&daemon);
    let root = logged
        .iter()
        .find(|event| event.event_type == EventType::MaintenanceCycleStarted)
        .unwrap();
    let terminal = logged
        .iter()
        .find(|event| {
            event.event_type == EventType::MaintenanceSummaryRequested
                && event.payload_bool("service_completed") == Some(true)
        })
        .unwrap();
    assert_eq!(terminal.payload_str("root_event_id"), Some(root.id.as_str()));
    assert_ne!(terminal.trace_id, root.trace_id);
    assert_eq!(terminal.source, root.source);
}

#[tokio::test(start_paused = true)]
async fn cancelled_queued_project_has_one_failed_terminal_and_a_failing_cli() {
    let daemon = daemon();
    let mut operator = daemon.inner.client.clone();
    operator
        .pause_pacing(PausePacingRequest {
            lanes: vec![],
            operator_origin: "test".into(),
        })
        .await
        .unwrap();
    let mut out = String::new();
    let command = run(daemon.inner.client.clone(), Some("sample"), &mut out);
    tokio::pin!(command);
    assert!(
        tokio::time::timeout(Duration::from_secs(1), &mut command).await.is_err(),
        "the project waits in a paused lane"
    );
    let ledger = WorkItemStore::load(&daemon.inner.path("work-items.json")).unwrap();
    let item = &ledger.items[0];
    let root_id = item.pending_root.as_ref().unwrap().id.clone();
    operator
        .cancel_work_item(CancelWorkItemRequest {
            id: item.id.clone(),
            operator_origin: "test".into(),
        })
        .await
        .unwrap();
    let error = command.await.expect_err("a cancelled run fails the command");
    assert!(error.to_string().starts_with("maintenance stopped: "), "{error}");

    // Let the daemon finish the cancelled run.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        daemon.inner.ctx.trace_writer.read(&root_id).is_some(),
        "service completed cancelled run"
    );
    let logged = events(&daemon);
    let terminals: Vec<_> = logged
        .iter()
        .filter(|event| event.event_type == EventType::ProjectRunCompleted)
        .collect();
    assert_eq!(terminals.len(), 1, "service must not duplicate the typed cancellation");
    assert_eq!(terminals[0].payload_bool("success"), Some(false));
}
