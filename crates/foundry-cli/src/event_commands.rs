use std::path::Path;

use anyhow::Result;

use foundry_sdk::trace::{ProcessResult, TraceIndex};

use crate::commands::parse_traceparent_from_env;
use crate::daemon::{DaemonTransport, connect_daemon_online, connect_daemon_required};
use crate::proto::foundry_client::FoundryClient;
use crate::proto::{
    EmitRequest, HistoryRequest, HistoryTrace, SpanRequest, StatusRequest, TraceRequest,
    TraceResponse, WatchRequest, WorkflowStatus,
};
use crate::render;

pub async fn emit(
    addr: &str,
    event_type: &str,
    project: &str,
    throttle: &str,
    payload: Option<String>,
    wait: bool,
) -> Result<()> {
    let mut client = crate::daemon::connect(addr).await?;

    let (env_trace_id, env_parent_span_id) = parse_traceparent_from_env();
    let request = EmitRequest {
        event_type: event_type.to_string(),
        project: project.to_string(),
        throttle: crate::commands::parse_throttle(throttle),
        payload_json: payload.unwrap_or_default(),
        trace_id: env_trace_id.unwrap_or_default(),
        span_id: String::new(), // daemon mints
        parent_span_id: env_parent_span_id.unwrap_or_default(),
        // A raw emit replays or hand-builds any event, possibly inside another
        // chain's trace (TRACEPARENT), so what dispatched the work is not
        // known here. Naming no source is the honest record; the typed
        // commands name theirs.
        source: None,
    };

    emit_with(&mut client, request, wait, &mut |text| print!("{text}")).await
}

/// Emit `request` through the daemon behind `client`; with `wait`, poll until
/// its trace is there and give that to `out` too.
pub async fn emit_with<T: DaemonTransport>(
    client: &mut FoundryClient<T>,
    request: EmitRequest,
    wait: bool,
    out: &mut dyn FnMut(&str),
) -> Result<()> {
    let response = client.emit(request).await?.into_inner();

    out(&format!("Event emitted: {}\n", response.event_id));

    if wait {
        out("Waiting for processing to complete...\n");
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            let trace_req = TraceRequest {
                event_id: response.event_id.clone(),
            };
            let trace_resp = client.trace(trace_req).await?.into_inner();
            if trace_resp.found {
                out(&render::event::flat_trace(&trace_resp, false));
                out(&total_line(&trace_resp));
                break;
            }
        }
    }

    Ok(())
}

/// The rule and the durations that close a rendered trace.
fn total_line(trace: &TraceResponse) -> String {
    let block_sum: u64 = trace.block_executions.iter().map(|b| b.duration_ms).sum();
    format!("---\nTotal: {}ms (blocks: {block_sum}ms)\n", trace.total_duration_ms)
}

pub async fn status(addr: &str, workflow_id: Option<String>, span: Option<String>) -> Result<()> {
    let mut client = connect_daemon_online(addr).await?;
    print!("{}", status_with(&mut client, workflow_id, span).await?);
    Ok(())
}

/// The active workflows the daemon behind `client` reports.
pub async fn status_with<T: DaemonTransport>(
    client: &mut FoundryClient<T>,
    workflow_id: Option<String>,
    span: Option<String>,
) -> Result<String> {
    // If `--span` is set, resolve it to a trace_id first so we can filter the
    // Status response.
    let target_trace_id: Option<String> = if let Some(span_id) = span.as_ref() {
        let span_response = client
            .span(SpanRequest {
                span_id: span_id.clone(),
            })
            .await?
            .into_inner();
        if !span_response.found {
            return Ok(format!("No span found with id: {span_id}\n"));
        }
        if span_response.trace_id.is_empty() {
            span_response.events.first().map(|event| event.trace_id.clone())
        } else {
            Some(span_response.trace_id)
        }
    } else {
        None
    };

    let request = StatusRequest {
        workflow_id: workflow_id.unwrap_or_default(),
    };

    let response = client.status(request).await?.into_inner();

    let workflows: Vec<WorkflowStatus> =
        filter_workflows_by_trace(response.workflows, target_trace_id.as_deref());

    Ok(if workflows.is_empty() {
        format!("{}\n", render::event::no_workflows_message(target_trace_id.as_deref()))
    } else {
        render::event::workflow_status_block(&workflows)
    })
}

/// Filter workflows by `trace_id`, returning all when `target` is `None`.
fn filter_workflows_by_trace(
    workflows: Vec<WorkflowStatus>,
    target: Option<&str>,
) -> Vec<WorkflowStatus> {
    match target {
        Some(trace_id) => workflows.into_iter().filter(|w| w.trace_id == trace_id).collect(),
        None => workflows,
    }
}

pub async fn watch(addr: &str, project: Option<String>) -> Result<()> {
    let mut client = connect_daemon_online(addr).await?;
    watch_with(&mut client, project, &mut |text| print!("{text}")).await
}

/// Give `out` each event the daemon behind `client` broadcasts, as it arrives,
/// until the stream ends.
pub async fn watch_with<T: DaemonTransport>(
    client: &mut FoundryClient<T>,
    project: Option<String>,
    out: &mut dyn FnMut(&str),
) -> Result<()> {
    let request = WatchRequest {
        project: project.unwrap_or_default(),
    };

    let mut stream = client.watch(request).await?.into_inner();

    while let Some(event) = stream.message().await? {
        out(&render::event::watch_line(&event));
    }

    Ok(())
}

pub async fn trace(addr: &str, event_id: &str, verbose: bool, flat: bool) -> Result<()> {
    let mut client = connect_daemon_online(addr).await?;
    let shown = trace_with(&mut client, event_id, verbose, flat).await?;
    if let Some(note) = shown.note {
        eprintln!("{note}");
    }
    print!("{}", shown.text);
    Ok(())
}

/// A rendered trace, and what stderr should say about how it was rendered.
#[derive(Debug, PartialEq, Eq)]
pub struct ShownTrace {
    pub text: String,
    pub note: Option<&'static str>,
}

/// The trace the daemon behind `client` holds for `event_id`.
pub async fn trace_with<T: DaemonTransport>(
    client: &mut FoundryClient<T>,
    event_id: &str,
    verbose: bool,
    flat: bool,
) -> Result<ShownTrace> {
    let request = TraceRequest {
        event_id: event_id.to_string(),
    };

    let response = client.trace(request).await?.into_inner();

    if !response.found {
        return Ok(ShownTrace {
            text: format!("No trace found for {event_id} (expired or unknown).\n"),
            note: None,
        });
    }

    // Legacy fallback: pre-OTel traces have no span_id on any event.
    let legacy = is_legacy_trace_response(&response);

    let mut text = if flat || legacy {
        render::event::flat_trace(&response, verbose)
    } else {
        let forest = crate::render::trace_tree::build_forest(
            response.events.clone(),
            response.block_executions.clone(),
        );
        let mut tree = String::new();
        crate::render::trace_tree::render(&forest, &mut tree);
        tree
    };
    text.push_str(&total_line(&response));

    Ok(ShownTrace {
        text,
        note: (legacy && !flat).then_some("(legacy trace: rendering flat)"),
    })
}

/// Returns `true` when no event in the response carries a `span_id`.
fn is_legacy_trace_response(response: &TraceResponse) -> bool {
    !response.events.is_empty() && response.events.iter().all(|e| e.span_id.is_empty())
}

/// Read all trace index entries from a single date directory.
fn read_index_from_dir(dir: &Path, project_filter: Option<&str>) -> Vec<TraceIndex> {
    // Best-effort: a missing date directory just means no traces for that
    // day; callers treat an empty listing the same as "not found".
    let Ok(entries) = foundry_sdk::files::read_dir(dir) else {
        return vec![];
    };
    let mut indices_with_time = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        // Best-effort: a trace file that can't be read or parsed is skipped
        // so one corrupt/unreadable file doesn't fail the whole listing; the
        // remaining valid traces are still returned.
        let content = match foundry_sdk::files::read_to_string(&path) {
            Ok(content) => content,
            Err(err) => {
                tracing::warn!(path = %path.display(), error = %err, "failed to read trace file, skipping");
                continue;
            }
        };
        let result = match serde_json::from_str::<ProcessResult>(&content) {
            Ok(result) => result,
            Err(err) => {
                tracing::warn!(path = %path.display(), error = %err, "failed to parse trace file, skipping");
                continue;
            }
        };
        let event_id = path.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string();
        let (event_type, project) = result
            .events
            .first()
            .map_or_default(|e| (e.event_type.to_string(), e.project.clone()));
        if let Some(filter) = project_filter
            && project != filter
        {
            continue;
        }
        let success = result.is_success();
        let trace_id = result.events.first().and_then(|e| e.trace_id.clone());
        let occurred_at =
            result.events.first().map_or_default(|event| event.occurred_at.to_rfc3339());
        indices_with_time.push((
            occurred_at,
            TraceIndex {
                event_id,
                event_type,
                project,
                success,
                total_duration_ms: result.total_duration_ms,
                trace_id,
            },
        ));
    }
    indices_with_time.sort_by(|(left_time, left), (right_time, right)| {
        right_time.cmp(left_time).then_with(|| left.event_id.cmp(&right.event_id))
    });
    indices_with_time.into_iter().map(|(_, index)| index).collect()
}

pub async fn history(
    addr: &str,
    offline: bool,
    date: Option<&str>,
    project: Option<&str>,
) -> Result<()> {
    let text = if offline {
        let today = foundry_sdk::time::UtcDateTime::now().date();
        history_offline(&foundry_sdk::paths::traces_dir(), date, project, today)
    } else {
        let hint = history_offline_hint(date, project);
        let mut client = connect_daemon_required(addr, &hint).await?;
        history_with(&mut client, date, project).await?
    };
    print!("{text}");
    Ok(())
}

/// The recorded traces the daemon behind `client` lists.
pub async fn history_with<T: DaemonTransport>(
    client: &mut FoundryClient<T>,
    date: Option<&str>,
    project: Option<&str>,
) -> Result<String> {
    let response = client
        .history(HistoryRequest {
            date: date.unwrap_or_default().to_string(),
            project: project.unwrap_or_default().to_string(),
            recent_days: 7,
        })
        .await?
        .into_inner();

    Ok(history_text(
        date,
        response.days.into_iter().map(|day| {
            (day.date, day.traces.into_iter().map(trace_index_from_proto).collect::<Vec<_>>())
        }),
    ))
}

/// The recorded traces under `base_dir`: those of `date`, or of the seven days
/// up to `today`.
pub fn history_offline(
    base_dir: &Path,
    date: Option<&str>,
    project: Option<&str>,
    today: jiff::civil::Date,
) -> String {
    if let Some(date_str) = date {
        let dir = base_dir.join(date_str);
        let indices = read_index_from_dir(&dir, project);
        history_text(Some(date_str), std::iter::once((date_str.to_string(), indices)))
    } else {
        let mut days = Vec::new();
        for offset in 0..7_i64 {
            let day = today - jiff::Span::new().days(offset);
            let date_str = day.to_string();
            let dir = base_dir.join(&date_str);
            let indices = read_index_from_dir(&dir, project);
            days.push((date_str, indices));
        }
        history_text(None, days)
    }
}

fn history_text<I>(requested_date: Option<&str>, days: I) -> String
where
    I: IntoIterator<Item = (String, Vec<TraceIndex>)>,
{
    let mut text = String::new();
    for (date, indices) in days {
        if indices.is_empty() {
            continue;
        }
        text.push_str(&render::event::trace_table(&date, &indices));
    }
    if text.is_empty() {
        text = match requested_date {
            Some(date) => format!("No traces found for {date}.\n"),
            None => "No traces found in the last 7 days.\n".to_string(),
        };
    }
    text
}

fn history_offline_hint(date: Option<&str>, project: Option<&str>) -> String {
    let mut command = String::from("foundry --offline history");
    if let Some(date) = date {
        command.push(' ');
        command.push_str(date);
    }
    if let Some(project) = project {
        command.push_str(" --project ");
        command.push_str(project);
    }
    command
}

fn trace_index_from_proto(trace: HistoryTrace) -> TraceIndex {
    TraceIndex {
        event_id: trace.event_id,
        event_type: trace.event_type,
        project: trace.project,
        success: trace.success,
        total_duration_ms: trace.total_duration_ms,
        trace_id: (!trace.trace_id.is_empty()).then_some(trace.trace_id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::TraceEvent;

    fn test_event_with_span_id(span_id: &str) -> TraceEvent {
        TraceEvent {
            event_id: "evt_1".to_string(),
            event_type: "x".to_string(),
            project: "p".to_string(),
            occurred_at: String::new(),
            throttle: 0,
            trace_id: String::new(),
            span_id: span_id.to_string(),
            parent_span_id: String::new(),
        }
    }

    // -- is_legacy_trace_response tests --

    #[test]
    fn detects_legacy_trace_when_all_events_lack_span_id() {
        let response = TraceResponse {
            found: true,
            events: vec![test_event_with_span_id(""), test_event_with_span_id("")],
            block_executions: vec![],
            total_duration_ms: 0,
        };
        assert!(is_legacy_trace_response(&response));
    }

    #[test]
    fn detects_modern_trace_when_some_events_have_span_id() {
        let response = TraceResponse {
            found: true,
            events: vec![test_event_with_span_id("abc"), test_event_with_span_id("")],
            block_executions: vec![],
            total_duration_ms: 0,
        };
        assert!(!is_legacy_trace_response(&response));
    }

    #[test]
    fn detects_modern_trace_when_all_events_have_span_id() {
        let response = TraceResponse {
            found: true,
            events: vec![
                test_event_with_span_id("abc"),
                test_event_with_span_id("def"),
            ],
            block_executions: vec![],
            total_duration_ms: 0,
        };
        assert!(!is_legacy_trace_response(&response));
    }

    #[test]
    fn empty_response_is_not_legacy() {
        let response = TraceResponse {
            found: true,
            events: vec![],
            block_executions: vec![],
            total_duration_ms: 0,
        };
        assert!(!is_legacy_trace_response(&response));
    }

    // -- filter_workflows_by_trace tests --

    fn test_workflow(workflow_id: &str, trace_id: &str) -> WorkflowStatus {
        WorkflowStatus {
            workflow_id: workflow_id.to_string(),
            workflow_type: "x".to_string(),
            project: "p".to_string(),
            state: "running".to_string(),
            started_at: String::new(),
            completed_at: String::new(),
            task_blocks: vec![],
            trace_id: trace_id.to_string(),
        }
    }

    #[test]
    fn filter_workflows_by_trace_returns_all_when_target_is_none() {
        let wfs = vec![test_workflow("a", "t1"), test_workflow("b", "t2")];
        let out = filter_workflows_by_trace(wfs, None);
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn filter_workflows_by_trace_keeps_only_matching_trace() {
        let wfs = vec![
            test_workflow("a", "t1"),
            test_workflow("b", "t2"),
            test_workflow("c", "t1"),
        ];
        let out = filter_workflows_by_trace(wfs, Some("t1"));
        let ids: Vec<_> = out.iter().map(|w| w.workflow_id.clone()).collect();
        assert_eq!(ids, vec!["a", "c"]);
    }

    #[test]
    fn filter_workflows_by_trace_returns_empty_when_no_match() {
        let wfs = vec![test_workflow("a", "t1")];
        let out = filter_workflows_by_trace(wfs, Some("nope"));
        assert!(out.is_empty(), "expected `out` to be empty: {out:?}");
    }

    // -- read_index_from_dir tests --

    #[test]
    fn read_index_from_dir_skips_corrupt_file_and_returns_remaining_valid_traces() {
        use foundry_sdk::event::{Event, EventType};
        use foundry_sdk::throttle::Throttle;
        use foundry_sdk::trace::BlockExecution;

        let dir = foundry_sdk::test_support::MemoryDir::new();

        let event = Event::new(
            EventType::GreetingRequested,
            "proj-a".to_string(),
            Throttle::Full,
            serde_json::json!({}),
        );
        let event_id = event.id.clone();
        let result = ProcessResult {
            events: vec![event],
            block_executions: vec![BlockExecution {
                block_name: "TestBlock".to_string(),
                trigger_event_id: event_id.clone(),
                success: true,
                summary: "ok".to_string(),
                emitted_event_ids: vec![],
                duration_ms: 1,
                raw_output: None,
                exit_code: Some(0),
                trigger_payload: serde_json::json!({}),
                emitted_payloads: vec![],
                audit_artifacts: vec![],
                span_id: None,
                parent_span_id: None,
            }],
            total_duration_ms: 1,
        };

        foundry_sdk::files::write(
            dir.path().join(format!("{event_id}.json")),
            serde_json::to_string_pretty(&result).expect("serialize"),
        )
        .expect("write good trace");
        foundry_sdk::files::write(dir.path().join("evt_bad.json"), "not valid json")
            .expect("write corrupt trace");

        let indices = read_index_from_dir(dir.path(), None);

        assert_eq!(indices.len(), 1);
        assert_eq!(indices[0].event_id, event_id);
    }
}
