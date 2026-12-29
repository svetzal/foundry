use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, RwLock};

use tokio::sync::broadcast;
use tonic::{Request, Response, Status};

use foundry_sdk::event::{Event, EventType};
use foundry_sdk::payload::{MajorUpgradeStatus, MajorUpgradesPlannedPayload};
use foundry_sdk::registry::Registry;
use foundry_sdk::throttle::Throttle;
use foundry_sdk::trace::{BlockExecution, ProcessResult};

use crate::proto::{
    EmitRequest, EmitResponse, StatusRequest, StatusResponse, WatchRequest, WatchResponse,
    WorkflowStatus,
};
use crate::trace_store::TraceStore;
use crate::workflow_tracker::{WorkflowGuard, WorkflowTracker};
use foundry_blocks::trace_writer::TraceWriter;
use foundry_engine::engine::Engine;

pub(super) fn parse_throttle(proto_value: i32) -> Throttle {
    match proto_value {
        1 => Throttle::DryRun,
        _ => Throttle::Full,
    }
}

pub(super) fn parse_emit_request(req: EmitRequest) -> Result<Event, Status> {
    let event_type: EventType =
        req.event_type.parse().map_err(|e| Status::invalid_argument(format!("{e}")))?;

    let throttle = parse_throttle(req.throttle);

    let payload: serde_json::Value = if req.payload_json.is_empty() {
        serde_json::json!({})
    } else {
        serde_json::from_str(&req.payload_json)
            .map_err(|e| Status::invalid_argument(format!("invalid payload JSON: {e}")))?
    };

    let trace_id = if req.trace_id.is_empty() {
        foundry_sdk::event::mint_trace_id()
    } else {
        req.trace_id
    };
    let request_span_id = if req.span_id.is_empty() {
        Some(foundry_sdk::event::mint_span_id())
    } else {
        Some(req.span_id)
    };
    let request_parent_span_id = if req.parent_span_id.is_empty() {
        None
    } else {
        Some(req.parent_span_id)
    };
    let source = req.source.map(super::work_item_ops::source_from_proto).transpose()?;
    Ok(Event::new(event_type, req.project, throttle, payload)
        .with_trace_id(Some(trace_id))
        .with_span_ids(request_span_id, request_parent_span_id)
        .with_source(source))
}

/// Extract per-project sub-traces from a system-level maintenance `ProcessResult`.
fn extract_per_project_traces(result: &ProcessResult) -> HashMap<String, ProcessResult> {
    let event_map: HashMap<&str, &Event> =
        result.events.iter().map(|e| (e.id.as_str(), e)).collect();

    let project_roots: Vec<&Event> = result
        .events
        .iter()
        .filter(|e| e.event_type == EventType::ProjectRunStarted && e.project != "system")
        .collect();

    let mut traces = HashMap::new();

    for root in project_roots {
        let project = &root.project;

        let events: Vec<Event> =
            result.events.iter().filter(|e| e.project == *project).cloned().collect();

        let block_executions: Vec<_> = result
            .block_executions
            .iter()
            .filter(|b| {
                event_map
                    .get(b.trigger_event_id.as_str())
                    .is_some_and(|e| e.project == *project)
            })
            .cloned()
            .collect();

        let total_duration_ms: u64 = block_executions.iter().map(|b| b.duration_ms).sum();

        traces.insert(
            project.clone(),
            ProcessResult {
                events,
                block_executions,
                total_duration_ms,
            },
        );
    }

    traces
}

/// The major-upgrade tasks a nightly summary phase planned, as root
/// `ExecutionRequested` events — one task per major, in plan order.
///
/// Empty unless the plan enabled dispatch (nightly, full throttle). Each event
/// describes a workflow root. A matching ledger obligation carries its exact
/// parent id for admission; otherwise the root is a fresh `foundry task`.
///
/// Each root is its own trace, so the plan event's source (the sentinel that
/// fired the cycle whose summary planned these) is copied onto it explicitly;
/// nothing else would carry it across the trace boundary.
pub(crate) fn planned_major_dispatches(summary: &ProcessResult) -> Vec<Event> {
    summary
        .events
        .iter()
        .filter(|event| event.event_type == EventType::MajorUpgradesPlanned)
        .filter_map(|event| {
            event
                .parse_payload::<MajorUpgradesPlannedPayload>()
                .map(|plan| (event, plan))
                .map_err(|error| {
                    // Best-effort: unreadable plans cannot dispatch work.
                    tracing::warn!(%error, "skipping unreadable major-upgrade plan");
                })
                .ok()
        })
        .filter(|(_, plan)| plan.dispatch_enabled && !plan.review)
        .flat_map(|(event, plan)| {
            plan.upgrades
                .into_iter()
                .filter(|m| m.status == MajorUpgradeStatus::Dispatch)
                .map(move |m| {
                    let mut payload = serde_json::json!({
                        "project": m.project, "workflow": "task", "prompt": m.objective,
                    });
                    if let Some(id) = event
                        .payload
                        .get("major_upgrade_resumes")
                        .and_then(|resumes| resumes.get(&m.objective))
                        .and_then(serde_json::Value::as_str)
                    {
                        payload["nightly_resume_item_id"] = id.into();
                    }
                    Event::new(EventType::ExecutionRequested, m.project, Throttle::Full, payload)
                        .with_trace_id(Some(foundry_sdk::event::mint_trace_id()))
                        .with_span_ids(Some(foundry_sdk::event::mint_span_id()), None)
                        .with_source(event.source.clone())
                })
        })
        .collect()
}

/// What one planned major became once admitted.
#[derive(Debug)]
pub(crate) enum MajorAdmission {
    /// A fresh task: this root goes through the engine, where the admission
    /// block queues it.
    Fresh(Box<Event>),
    /// A continuation of preserved work: already queued by the resume path.
    Resumed(Box<foundry_sdk::work_item::WorkItem>),
}

/// Resolve the planner's exact parent through the same fail-closed admission
/// used by owner resumes. Either way the item ends up `queued`, for the
/// pacing scheduler to start.
pub(crate) async fn prepare_major_dispatch(
    event: Event,
    ctx: &super::RuntimeContext,
    stores: &super::work_item_ops::ResumeStores<'_>,
) -> Result<MajorAdmission, tonic::Status> {
    let Some(id) = event.payload.get("nightly_resume_item_id").and_then(serde_json::Value::as_str)
    else {
        return Ok(MajorAdmission::Fresh(Box::new(event)));
    };
    let (package, target, project) = event
        .payload
        .get("prompt")
        .and_then(serde_json::Value::as_str)
        .and_then(foundry_blocks::dependency_updates::majors::parse_objective)
        .filter(|(_, _, project)| *project == event.project)
        .ok_or_else(|| {
            Status::failed_precondition("nightly continuation has no exact upgrade identity")
        })?;
    let source = super::work_item_ops::ResumeSource::Nightly {
        project,
        package,
        target,
    };
    let child = super::work_item_ops::admit_resume(
        stores,
        ctx,
        id.to_string(),
        source,
        super::work_item_ops::ScheduleHints::default(),
    )
    .await?;
    Ok(MajorAdmission::Resumed(Box::new(child)))
}

/// A boxed `run_workflow`, so a workflow can start further workflows (the
/// majors lane) without an infinitely recursive future type.
fn run_workflow_boxed(
    event: Event,
    ctx: super::RuntimeContext,
) -> Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    Box::pin(run_workflow(
        event,
        ctx.engine,
        ctx.trace_store,
        ctx.workflow_tracker,
        ctx.trace_writer,
        ctx.event_tx,
        ctx.registry,
    ))
}

/// Admit the planned major-upgrade tasks to the queue, each as its own
/// tracked workflow root, in plan order. The pacing scheduler starts them:
/// two on one repository run one after the other, since each builds, tests
/// and may land on trunk, and two at once would race to land.
fn dispatch_major_upgrades(dispatches: Vec<Event>, ctx: super::RuntimeContext) {
    if dispatches.is_empty() {
        return;
    }
    tracing::info!(count = dispatches.len(), "admitting major-upgrade tasks");
    let commands: Arc<foundry_sdk::gateway::RepositoryCommands> =
        Arc::new(foundry_sdk::gateway::run_repository_command);
    tokio::spawn(async move {
        run_major_upgrades(
            dispatches,
            ctx,
            &super::work_item_ops::ResumeStores {
                ledger: &foundry_sdk::paths::work_items_path(),
                campaigns: &foundry_sdk::paths::campaigns_path(),
                pacing: &foundry_sdk::pacing::PacingPaths::from_env(),
                commands: &commands,
            },
        )
        .await;
    });
}

pub(crate) async fn run_major_upgrades(
    dispatches: Vec<Event>,
    ctx: super::RuntimeContext,
    stores: &super::work_item_ops::ResumeStores<'_>,
) {
    for event in dispatches {
        let project = event.project.clone();
        let parent = event.payload.get("nightly_resume_item_id").cloned();
        match prepare_major_dispatch(event, &ctx, stores).await {
            Ok(MajorAdmission::Fresh(event)) => {
                tracing::info!(project = %event.project, event_id = %event.id, "admitting a major-upgrade task");
                super::track_workflow(&event, &ctx.workflow_tracker);
                run_workflow_boxed(*event, ctx.clone()).await;
            }
            Ok(MajorAdmission::Resumed(child)) => {
                tracing::info!(project = %child.project, item_id = %child.id, "queued a major-upgrade continuation");
            }
            Err(error) => {
                // Best-effort: independent planned upgrades can still run after
                // this admission failure is reported; the selected obligation
                // and any staged failed child remain in the authoritative ledger.
                tracing::error!(%error, %project, parent_id = ?parent,
                    "nightly major continuation admission failed; execution not dispatched");
            }
        }
    }
}

/// The work source the cycle's root event carried, for the summary phase to
/// inherit.
///
/// The summary phase is a fresh trace, and the source is the one envelope
/// field it must carry over: it plans the majors lane, and each major-upgrade
/// task it dispatches records what fired the cycle — the sentinel, or the
/// operator who ran `foundry run` — not nothing.
fn cycle_root_source(
    result: &ProcessResult,
    root_event_id: &str,
) -> Option<foundry_sdk::work_source::WorkSource> {
    result
        .events
        .iter()
        .find(|event| event.id == root_event_id)
        .and_then(|event| event.source.clone())
}

/// After a system-level maintenance cycle completes, write per-project sub-traces
/// to disk and emit `MaintenanceSummaryRequested` for the summary phase. When
/// the summary phase plans major-upgrade tasks for dispatch, start them.
///
/// `interrupted` is set when foundryd, restarting, closes a cycle it was
/// stopped during (see `recovery`); the summary then says so, and the summary
/// phase plans no major-upgrade dispatches.
pub(super) async fn finalise_system_maintenance(
    result: &ProcessResult,
    ctx: &super::RuntimeContext,
    throttle: Throttle,
    root_event_id: &str,
    interrupted: Option<foundry_sdk::payload::InterruptedCycle>,
) {
    let engine = &ctx.engine;
    let trace_writer = &ctx.trace_writer;
    let registry = &ctx.registry;
    // Extract skipped projects before any .await — RwLock guards must not cross await points.
    // A poisoned registry lock must not abort the maintenance summary: log it
    // and degrade to an empty skipped-project list rather than taking down
    // the daemon (foundryd is long-lived state — see AGENTS.md Failure Policy).
    let skipped_projects: Vec<String> = match foundry_sdk::error::read_lock(registry, "registry") {
        Ok(reg) => reg
            .projects
            .iter()
            .filter(|p| p.skip.is_some())
            .map(|p| p.name.clone())
            .collect(),
        Err(e) => {
            tracing::error!(error = %e, "registry lock poisoned; maintenance summary will report no skipped projects");
            Vec::new()
        }
    };

    let per_project = extract_per_project_traces(result);
    let mut project_trace_ids: HashMap<String, String> = HashMap::new();

    for (project_name, sub_result) in &per_project {
        if let Some(root_evt) =
            sub_result.events.iter().find(|e| e.event_type == EventType::ProjectRunStarted)
        {
            let sub_id = root_evt.id.clone();
            if let Err(e) = trace_writer.write(&sub_id, sub_result) {
                tracing::warn!(
                    error = %e,
                    project = %project_name,
                    "failed to write per-project trace"
                );
            }
            project_trace_ids.insert(project_name.clone(), sub_id);
        }
    }

    // Mint both ids here: this is a fresh workflow root. `finalise` opens a new
    // `engine.process` chain for the summary phase, and `stamp_context` only
    // ever *inherits* the ids from the trigger — a bare `Event::new` carries
    // `None`, so the whole triage + summary fan-out (`MaintenanceTriageCompleted`,
    // `MaintenanceTriageDigestWritten`, the generated summary) inherits `None`
    // and lands in the event log untraceable. The trace groups this summary
    // phase; the span groups it as a root (`MaintenanceSummaryRequested` is a
    // span opener, so each sink inherits this root span). No parent span — the
    // maintenance cycle that produced `result` was a separate root chain.
    let summary_event = Event::new(
        EventType::MaintenanceSummaryRequested,
        "system".to_string(),
        throttle,
        serde_json::json!({
            "project_trace_ids": project_trace_ids,
            "skipped_projects": skipped_projects,
            "total_duration_ms": result.total_duration_ms,
            "root_event_id": root_event_id,
            "interrupted": interrupted,
        }),
    )
    .with_trace_id(Some(foundry_sdk::event::mint_trace_id()))
    .with_span_ids(Some(foundry_sdk::event::mint_span_id()), None)
    .with_source(cycle_root_source(result, root_event_id));

    let mut summary_result = engine.process(summary_event.clone()).await;

    // The summary root is published when admitted, before its agent runs.
    // Give its final notification a separate id and an explicit completion
    // marker so a CLI waits through the whole queued summary traversal.
    let mut completed = summary_event.clone();
    completed.id = format!("evt_completed_{}", summary_event.id);
    completed.payload["service_completed"] = serde_json::json!(true);
    completed.causation_id = Some(summary_event.id.clone());
    publish_completion(ctx, &summary_event.id, completed, &mut summary_result).await;

    if let Err(e) = trace_writer.write(&summary_event.id, &summary_result) {
        tracing::warn!(error = %e, "failed to write summary trace");
    }

    dispatch_major_upgrades(planned_major_dispatches(&summary_result), ctx.clone());
}

async fn publish_completion(
    ctx: &super::RuntimeContext,
    trace_root_id: &str,
    completed: Event,
    result: &mut ProcessResult,
) {
    // A subscriber may query Trace immediately on receipt. Make the final
    // result available before the durable notification is broadcast.
    result.events.push(completed.clone());
    if let Err(error) = ctx.trace_writer.write(trace_root_id, result) {
        tracing::warn!(%error, event_id = trace_root_id, "failed to write completion trace");
    }
    ctx.trace_store.insert(trace_root_id.to_string(), result.clone());
    if let Err(error) = ctx.engine.publish_required(completed.clone()).await {
        tracing::error!(%error, event_id = %completed.id, "could not persist service completion");
        result.events.retain(|event| event.id != completed.id);
        let mut failure =
            BlockExecution::new("Publish service completion", &completed.id, 0, completed.payload);
        failure.summary = format!("completion persistence failed: {error}");
        result.block_executions.push(failure);
        ctx.trace_store.insert(trace_root_id.to_string(), result.clone());
    }
}

pub(super) async fn run_workflow(
    event: Event,
    engine: Arc<Engine>,
    trace_store: Arc<TraceStore>,
    tracker: Arc<WorkflowTracker>,
    trace_writer: Arc<TraceWriter>,
    event_tx: broadcast::Sender<Event>,
    registry: Arc<RwLock<Registry>>,
) {
    run_workflow_result(event, engine, trace_store, tracker, trace_writer, event_tx, registry)
        .await;
}

pub(super) async fn run_workflow_result(
    event: Event,
    engine: Arc<Engine>,
    trace_store: Arc<TraceStore>,
    tracker: Arc<WorkflowTracker>,
    trace_writer: Arc<TraceWriter>,
    event_tx: broadcast::Sender<Event>,
    registry: Arc<RwLock<Registry>>,
) -> ProcessResult {
    let event_id = event.id.clone();
    let root_event_type = event.event_type.clone();
    let root_project = event.project.clone();
    let root_throttle = event.throttle;

    let ctx = super::RuntimeContext {
        engine: Arc::clone(&engine),
        trace_store: Arc::clone(&trace_store),
        workflow_tracker: Arc::clone(&tracker),
        trace_writer: Arc::clone(&trace_writer),
        event_tx: event_tx.clone(),
        registry: Arc::clone(&registry),
    };
    let _guard = WorkflowGuard::new(tracker, event_id.clone());

    let root = event.clone();
    let mut result = engine.process(event).await;

    tracing::info!(
        total_events = result.events.len(),
        blocks_executed = result.block_executions.len(),
        "event chain complete"
    );

    if root_event_type == EventType::MaintenanceCycleStarted && root_project == "system" {
        // The summary can inspect its originating cycle's trace while it
        // runs, so retain the original pre-summary trace persistence.
        if let Err(error) = trace_writer.write(&event_id, &result) {
            tracing::warn!(%error, event_id = %event_id, "failed to write cycle trace before summary");
        }
        finalise_system_maintenance(&result, &ctx, root_throttle, &event_id, None).await;
    } else if root_event_type == EventType::ProjectRunStarted
        && root.payload.get(foundry_blocks::blocks::ADMITTED_WORK_ITEM_KEY).is_none()
        && !result
            .events
            .iter()
            .any(|event| event.event_type == EventType::ProjectRunCompleted)
    {
        let success = result.is_success();
        let completed = Event::new(
            EventType::ProjectRunCompleted,
            root_project,
            root_throttle,
            serde_json::json!({
                "success": success,
                "root_event_id": event_id,
                "service_completed": true,
            }),
        )
        .with_trace_id(root.trace_id.clone())
        .with_source(root.source.clone())
        .with_span_ids(root.span_id.clone(), root.parent_span_id.clone())
        .with_causation_id(Some(event_id.clone()));
        let mut completed = completed;
        completed.id = format!("evt_completed_{event_id}");
        publish_completion(&ctx, &event_id, completed, &mut result).await;
    }

    if let Err(e) = trace_writer.write(&event_id, &result) {
        tracing::warn!(error = %e, event_id = %event_id, "failed to write trace to disk");
    }

    trace_store.insert(event_id, result.clone());
    result
}

/// Refuse a task dispatch whose pacing or lineage fields could never be
/// honoured: a `--after` id that is not in the ledger, a `--not-before` that
/// is not a time, or a `--continues` id that is unknown, belongs to another
/// project or is no longer open. Checked here, before anything is spawned, so
/// the submitter is told now and a refused dispatch admits and runs nothing.
/// Every other root passes through untouched.
fn check_dispatch_fields(event: &Event, work_items_path: &std::path::Path) -> Result<(), Status> {
    if event.event_type != EventType::ExecutionRequested {
        return Ok(());
    }
    if let Some(not_before) = event.payload.get("not_before") {
        let text = not_before.as_str().ok_or_else(|| {
            Status::invalid_argument("not_before must be an RFC 3339 time as a string")
        })?;
        super::work_item_ops::parse_not_before(text)?;
    }
    let depends_on = id_list(event, "depends_on")?;
    let continues = id_list(event, "continues")?;
    if depends_on.is_empty() && continues.is_empty() {
        return Ok(());
    }
    let store = foundry_sdk::work_item::WorkItemStore::load(work_items_path)
        .map_err(|error| Status::internal(format!("work-item ledger is unreadable: {error}")))?;
    super::work_item_ops::require_known_dependencies(&store, &depends_on)?;
    super::work_item_ops::require_open_continuations(&store, &event.project, &continues)
}

/// The work-item ids under `key` in a dispatch payload; empty when absent.
fn id_list(event: &Event, key: &str) -> Result<Vec<String>, Status> {
    event.payload.get(key).map_or_else(
        || Ok(Vec::new()),
        |value| {
            serde_json::from_value(value.clone()).map_err(|_| {
                Status::invalid_argument(format!("{key} must be an array of work item ids"))
            })
        },
    )
}

pub(super) fn emit_rpc(
    ctx: &super::RuntimeContext,
    work_items_path: &std::path::Path,
    request: Request<EmitRequest>,
) -> Result<Response<EmitResponse>, Status> {
    let event = parse_emit_request(request.into_inner())?;
    check_dispatch_fields(&event, work_items_path)?;
    let event_id = event.id.clone();

    tracing::info!(
        event_id = %event_id,
        event_type = %event.event_type,
        project = %event.project,
        throttle = %event.throttle,
        "event accepted, spawning background processing"
    );

    super::spawn_workflow(event, ctx);

    Ok(Response::new(EmitResponse {
        event_id,
        workflow_id: String::new(),
    }))
}

pub(super) fn status_rpc(
    workflow_tracker: &Arc<WorkflowTracker>,
    request: Request<StatusRequest>,
) -> Response<StatusResponse> {
    let req = request.into_inner();
    let filter_id = req.workflow_id;

    let active = workflow_tracker.list();

    let workflows = active
        .into_iter()
        .filter(|w| filter_id.is_empty() || w.event_id == filter_id)
        .map(|w| WorkflowStatus {
            workflow_id: w.event_id,
            workflow_type: w.event_type,
            project: w.project,
            state: "running".to_string(),
            started_at: w.started_at.to_rfc3339(),
            completed_at: String::new(),
            task_blocks: vec![],
            trace_id: w.trace_id,
        })
        .collect();

    Response::new(StatusResponse { workflows })
}

type WatchStream = Pin<Box<dyn tokio_stream::Stream<Item = Result<WatchResponse, Status>> + Send>>;

pub(super) fn watch_rpc(
    event_tx: &broadcast::Sender<Event>,
    request: Request<WatchRequest>,
) -> Response<WatchStream> {
    let span = tracing::info_span!("watch");
    let _guard = span.enter();

    let project_filter = request.into_inner().project;
    let mut rx = event_tx.subscribe();

    tracing::info!(project = %project_filter, "watch stream started");

    let stream = async_stream::stream! {
        loop {
            match rx.recv().await {
                Ok(event) => {
                    if project_filter.is_empty() || event.project == project_filter {
                        yield Ok(WatchResponse {
                            event_id: event.id.clone(),
                            event_type: event.event_type.to_string(),
                            project: event.project.clone(),
                            payload_json: event.payload.to_string(),
                            trace_id: event.trace_id.clone().unwrap_or_default(),
                            span_id: event.span_id.clone().unwrap_or_default(),
                            parent_span_id: event.parent_span_id.clone().unwrap_or_default(),
                        });
                    }
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!(missed = n, "watch subscriber lagged, skipping missed events");
                }
                Err(broadcast::error::RecvError::Closed) => {
                    break;
                }
            }
        }
    };

    Response::new(Box::pin(stream))
}

#[cfg(test)]
mod tests {
    use foundry_sdk::event::{Event, EventType};
    use foundry_sdk::throttle::Throttle;
    use foundry_sdk::trace::{BlockExecution, ProcessResult};

    use crate::proto::EmitRequest;

    use super::{
        extract_per_project_traces, parse_emit_request, parse_throttle, planned_major_dispatches,
    };

    fn basic_emit_request() -> EmitRequest {
        EmitRequest {
            event_type: "project_run_started".to_string(),
            project: "my-project".to_string(),
            throttle: 0,
            payload_json: String::new(),
            trace_id: String::new(),
            span_id: String::new(),
            parent_span_id: String::new(),
            source: None,
        }
    }

    #[test]
    fn parse_emit_request_without_a_source_names_none() {
        let event = parse_emit_request(basic_emit_request()).expect("should parse");
        assert!(event.source.is_none(), "an older client's request names no source");
    }

    #[test]
    fn parse_emit_request_carries_the_operator_source_onto_the_root() {
        let mut req = basic_emit_request();
        req.source = Some(crate::proto::WorkSource {
            kind: "operator".to_string(),
            r#ref: "workbench".to_string(),
            cycle: None,
        });
        let event = parse_emit_request(req).expect("should parse");
        assert_eq!(event.source, Some(foundry_sdk::work_source::WorkSource::operator("workbench")));
    }

    #[test]
    fn parse_emit_request_rejects_an_unknown_source_kind_or_blank_ref() {
        let mut unknown = basic_emit_request();
        unknown.source = Some(crate::proto::WorkSource {
            kind: "dashboard".to_string(),
            r#ref: "x".to_string(),
            cycle: None,
        });
        assert_eq!(parse_emit_request(unknown).unwrap_err().code(), tonic::Code::InvalidArgument);

        let mut blank = basic_emit_request();
        blank.source = Some(crate::proto::WorkSource {
            kind: "operator".to_string(),
            r#ref: "  ".to_string(),
            cycle: None,
        });
        assert_eq!(parse_emit_request(blank).unwrap_err().code(), tonic::Code::InvalidArgument);
    }

    #[test]
    fn parse_throttle_one_maps_to_dry_run() {
        assert_eq!(parse_throttle(1), Throttle::DryRun);
    }

    #[test]
    fn parse_throttle_any_other_value_maps_to_full() {
        assert_eq!(parse_throttle(0), Throttle::Full);
        assert_eq!(parse_throttle(2), Throttle::Full);
        assert_eq!(parse_throttle(-1), Throttle::Full);
    }

    #[test]
    fn parse_emit_request_valid_parses_event_type_and_project() {
        let event = parse_emit_request(basic_emit_request()).expect("should parse");
        assert_eq!(event.event_type, EventType::ProjectRunStarted);
        assert_eq!(event.project, "my-project");
        assert_eq!(event.throttle, Throttle::Full);
    }

    #[test]
    fn parse_emit_request_invalid_payload_json_returns_invalid_argument() {
        let mut req = basic_emit_request();
        req.payload_json = "not valid json {{{".to_string();
        let err = parse_emit_request(req).unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }

    #[test]
    fn parse_emit_request_empty_trace_id_mints_32_char_hex() {
        let event = parse_emit_request(basic_emit_request()).unwrap();
        let trace_id = event.trace_id.expect("trace_id must be set");
        assert_eq!(trace_id.len(), 32);
        assert!(trace_id.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn parse_emit_request_supplied_trace_id_is_preserved() {
        let mut req = basic_emit_request();
        req.trace_id = "abcdef0123456789abcdef0123456789".to_string();
        let event = parse_emit_request(req).unwrap();
        assert_eq!(event.trace_id.as_deref(), Some("abcdef0123456789abcdef0123456789"));
    }

    #[test]
    fn parse_emit_request_empty_span_id_mints_16_char_hex() {
        let event = parse_emit_request(basic_emit_request()).unwrap();
        let span_id = event.span_id.expect("span_id must be set");
        assert_eq!(span_id.len(), 16);
        assert!(span_id.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn parse_emit_request_empty_parent_span_id_stays_none() {
        let event = parse_emit_request(basic_emit_request()).unwrap();
        assert!(event.parent_span_id.is_none());
    }

    #[test]
    fn parse_emit_request_supplied_parent_span_id_is_preserved() {
        let mut req = basic_emit_request();
        req.parent_span_id = "fedcba9876543210".to_string();
        let event = parse_emit_request(req).unwrap();
        assert_eq!(event.parent_span_id.as_deref(), Some("fedcba9876543210"));
    }

    fn event(event_type: EventType, project: &str) -> Event {
        Event::new(event_type, project.to_string(), Throttle::Full, serde_json::json!({}))
    }

    #[test]
    fn extract_per_project_traces_partitions_events_by_project() {
        let sys_root = event(EventType::MaintenanceCycleStarted, "system");
        let alpha_start = event(EventType::ProjectRunStarted, "proj-a");
        let alpha_end = event(EventType::ProjectRunCompleted, "proj-a");
        let beta_start = event(EventType::ProjectRunStarted, "proj-b");

        let block_a = {
            let mut b = BlockExecution::new("blk-a", &alpha_start.id, 100, serde_json::json!({}));
            b.success = true;
            b
        };
        let block_sys = BlockExecution::new("blk-sys", &sys_root.id, 50, serde_json::json!({}));

        let result = ProcessResult {
            events: vec![sys_root, alpha_start, alpha_end, beta_start],
            block_executions: vec![block_a, block_sys],
            total_duration_ms: 250,
        };

        let traces = extract_per_project_traces(&result);

        assert_eq!(traces.len(), 2, "one trace per non-system project");

        let a = traces.get("proj-a").expect("proj-a must be present");
        assert_eq!(a.events.len(), 2);
        assert_eq!(a.block_executions.len(), 1);
        assert_eq!(a.total_duration_ms, 100);

        let b = traces.get("proj-b").expect("proj-b must be present");
        assert_eq!(b.events.len(), 1);
        assert!(b.block_executions.is_empty());
        assert_eq!(b.total_duration_ms, 0);
    }

    #[test]
    fn extract_per_project_traces_excludes_system_project() {
        let result = ProcessResult {
            events: vec![event(EventType::MaintenanceCycleStarted, "system")],
            block_executions: vec![],
            total_duration_ms: 0,
        };
        assert!(extract_per_project_traces(&result).is_empty());
    }

    fn plan_event(dispatch_enabled: bool, review: bool) -> Event {
        let upgrade = |package: &str, status: &str| {
            serde_json::json!({
                "project": "alpha", "ecosystem": "npm", "manifest": ".", "package": package,
                "from": "1.0.0", "to": "2.0.0",
                "objective": format!("Upgrade {package} from 1.0.0 to 2.0.0 in alpha: adapt call sites, keep all gates green."),
                "command": "foundry task alpha '...'", "status": status,
            })
        };
        Event::new(
            EventType::MajorUpgradesPlanned,
            "system".to_string(),
            Throttle::Full,
            serde_json::json!({
                "upgrades": [upgrade("x", "dispatch"), upgrade("y", "overflow"), upgrade("z", "dispatch")],
                "per_project_cap": 2, "per_night_cap": 6,
                "dispatch_enabled": dispatch_enabled, "review": review,
            }),
        )
    }

    fn summary_with(events: Vec<Event>) -> ProcessResult {
        ProcessResult {
            events,
            block_executions: vec![],
            total_duration_ms: 0,
        }
    }

    #[test]
    fn planned_dispatches_become_separate_task_roots_in_plan_order() {
        let dispatches = planned_major_dispatches(&summary_with(vec![plan_event(true, false)]));

        assert_eq!(dispatches.len(), 2, "only dispatch entries run");
        assert!(dispatches.iter().all(|e| e.event_type == EventType::ExecutionRequested));
        assert_eq!(dispatches[0].payload["workflow"], "task");
        assert!(dispatches[0].payload["prompt"].as_str().unwrap().starts_with("Upgrade x from"));
        assert!(dispatches[1].payload["prompt"].as_str().unwrap().starts_with("Upgrade z from"));
        assert_ne!(dispatches[0].trace_id, dispatches[1].trace_id, "each task is its own trace");
        assert!(dispatches[0].parent_span_id.is_none(), "each task is a root");
    }

    #[test]
    fn planned_dispatches_carry_the_plan_events_source_across_the_trace_boundary() {
        use foundry_sdk::work_source::WorkSource;
        let plan =
            plan_event(true, false).with_source(Some(WorkSource::sentinel("nightly-maintenance")));
        let dispatches = planned_major_dispatches(&summary_with(vec![plan]));
        assert_eq!(dispatches.len(), 2);
        assert!(
            dispatches
                .iter()
                .all(|e| e.source == Some(WorkSource::sentinel("nightly-maintenance"))),
            "a fresh root carries nothing unless the plan's source is copied onto it"
        );

        let unsourced = planned_major_dispatches(&summary_with(vec![plan_event(true, false)]));
        assert!(unsourced.iter().all(|e| e.source.is_none()));
    }

    #[test]
    fn nothing_is_dispatched_under_dry_run_or_for_a_review() {
        assert!(
            planned_major_dispatches(&summary_with(vec![plan_event(false, false)])).is_empty(),
            "expected `planned_major_dispatches(&summary_with(vec![plan_event(false, false)]))` to be empty: {:?}",
            planned_major_dispatches(&summary_with(vec![plan_event(false, false)]))
        );
        assert!(
            planned_major_dispatches(&summary_with(vec![plan_event(true, true)])).is_empty(),
            "expected `planned_major_dispatches(&summary_with(vec![plan_event(true, true)]))` to be empty: {:?}",
            planned_major_dispatches(&summary_with(vec![plan_event(true, true)]))
        );
        assert!(
            planned_major_dispatches(&summary_with(vec![])).is_empty(),
            "expected `planned_major_dispatches(&summary_with(vec![]))` to be empty: {:?}",
            planned_major_dispatches(&summary_with(vec![]))
        );
    }
}
