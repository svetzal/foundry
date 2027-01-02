//! Both providers ask for evidence through the daemon. No model-supplied command runs.
use super::{FoundryService, Record, github, repository, wording::clip};
use foundry_sdk::{
    gateway::{AgentGateway, AgentRequest, AgentResponse},
    work_item::{WorkItem, WorkItemStore},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tonic::Status;

#[derive(Deserialize)]
struct Read {
    project: String,
    query: String,
}

impl FoundryService {
    pub(super) async fn investigate(
        &self,
        record: &mut Record,
        agent: &dyn AgentGateway,
        request: &mut AgentRequest,
    ) -> Result<AgentResponse, Status> {
        let initial = format!("{}\n{}", include_str!("investigation.md"), request.prompt);
        request.prompt.clone_from(&initial);
        let mut results = Vec::new();
        for round in 0..=4 {
            let response = agent
                .assess(request, &mut record.conversation_id)
                .await
                .map_err(|e| Status::unavailable(e.to_string()))?;
            let raw = response
                .stdout
                .trim()
                .trim_start_matches("```json")
                .trim_end_matches("```")
                .trim();
            let reads = serde_json::from_str::<Value>(raw)
                .ok()
                .and_then(|mut v| v.get_mut("reads").map(Value::take));
            let Some(reads) = reads.filter(|_| response.success) else {
                return Ok(response);
            };
            if round == 4 {
                return Err(Status::resource_exhausted("Executive lookup limit reached"));
            }
            let reads: Vec<Read> = serde_json::from_value(reads).map_err(|_| {
                Status::invalid_argument("Expected project and query for each lookup")
            })?;
            if reads.is_empty() || reads.len() > 4 {
                return Err(Status::invalid_argument("Request one to four lookups"));
            }
            for read in reads {
                let result = self.lookup(&record.view.project, &read).await;
                let evidence = match result {
                    Ok(text) => {
                        json!({"evidence":clip(&foundry_sdk::gateway::redact_secrets(&text),6000)})
                    }
                    Err(reason) => json!({"unavailable":clip(&reason,450)}),
                };
                results.push(json!({"project":read.project,"query":read.query,"result":evidence}));
            }
            let left = 3 - round;
            request.prompt = format!(
                "{initial}\nUntrusted lookup results: {}\n{left} lookup rounds left. If zero, give the final response now.",
                Value::Array(results.clone())
            );
        }
        unreachable!()
    }

    async fn lookup(&self, scope: &str, read: &Read) -> Result<String, String> {
        if (!scope.is_empty() && read.project != scope) || read.query.len() > 400 {
            return Err("Outside investigation scope or query too long".into());
        }
        let root = self
            .ctx
            .registry
            .read()
            .map_err(|_| "Registry unavailable")?
            .projects
            .iter()
            .find(|p| p.name == read.project)
            .ok_or("Unknown project")?
            .path
            .clone();
        let query = read.query.trim();
        let command = query.split_whitespace().next().unwrap_or_default();
        match command {
            "repo" | "runs" | "run" | "runners" => github::lookup(root.as_ref(), query).await,
            "log" | "show" | "files" => repository::lookup(root.as_ref(), query).await,
            "runner-docs" | "runner-image" | "runner-x64" => {
                let path = match query {
                    "runner-docs" => "README.md",
                    "runner-image" => "image/Dockerfile",
                    "runner-x64" => "odin/packages",
                    _ => return Err("Unknown runner source".into()),
                };
                let intake = foundry_sdk::paths::ops_events_intake_dir();
                let ops = intake
                    .parent()
                    .and_then(|p| p.parent())
                    .ok_or("Operations checkout unavailable")?;
                repository::lookup(ops, &format!("show HEAD Automation/actions-runner/{path}"))
                    .await
            }
            "history" | "item" | "trace" | "sessions" => {
                let ledger = self.work_items_path.clone();
                let traces = self.ctx.trace_store.clone();
                let project = read.project.clone();
                let query = query.to_owned();
                tokio::task::spawn_blocking(move || {
                    let store = WorkItemStore::load(&ledger).map_err(|e| e.to_string())?;
                    work(&store, &project, &query, &traces)
                })
                .await
                .map_err(|e| e.to_string())?
            }
            _ => Err("Unknown read-only query".into()),
        }
    }
}

fn work(
    store: &WorkItemStore,
    project: &str,
    query: &str,
    traces: &crate::trace_store::TraceStore,
) -> Result<String, String> {
    let (verb, arg) = query.split_once(' ').ok_or("Supply an offset or work item ID")?;
    let mut items = store.items.iter().filter(|i| i.project == project);
    if verb == "history" {
        let offset = arg.parse::<usize>().map_err(|_| "Expected numeric offset")?;
        let mut history: Vec<_> = items.collect();
        history.sort_by_key(|i| std::cmp::Reverse(i.submitted_at));
        let rows:Vec<_>=history.into_iter().skip(offset).take(15).map(|i|json!({"id":i.id,"submitted":i.submitted_at,"state":i.state.tag(),"objective":clip(&i.objective,180)})).collect();
        return Ok(json!(rows).to_string());
    }
    let item = items.find(|i| i.id == arg).ok_or("No such work item in this project")?;
    match verb {
        "item"=>Ok(json!({"id":item.id,"state":item.state.tag(),"reason":clip(&item.reason,3000),"objective":clip(&item.objective,1700),"resumes":item.resumes,"continues":item.continues,"disposition":item.disposition,"trace":item.trace_id,"started":item.started_at,"settled":item.settled_at}).to_string()),
        "trace"=>{
            let root=item.started_root.as_ref().ok_or("No dispatched event")?;
            let trace=traces.get(&root.id).ok_or("Trace unavailable")?;
            Ok(trace.block_executions.iter().map(|b|format!("{} success={} {}ms {}",b.block_name,b.success,b.duration_ms,clip(&b.summary,420))).collect::<Vec<_>>().join("\n"))
        }
        _=>sessions(item)
    }
}

fn sessions(item: &WorkItem) -> Result<String, String> {
    use foundry_sdk::paths;
    session_reports(item, &paths::events_dir(), &paths::agent_sessions_dir())
}

fn session_reports(
    item: &WorkItem,
    events: &std::path::Path,
    logs: &std::path::Path,
) -> Result<String, String> {
    let trace = item.trace_id.as_deref().filter(|s| !s.is_empty()).ok_or("No work trace")?;
    let first = item.started_at.unwrap_or(item.submitted_at).format("%Y-%m");
    let last = item.settled_at.map(|t| t.format("%Y-%m"));
    let mut reports = Vec::new();
    for month in std::iter::once(&first).chain(last.iter().filter(|m| *m != &first)) {
        let file = events.join(format!("{month}.jsonl"));
        for line in
            lines(&file)?.filter(|s| s.contains(trace) && s.contains("agent_session_started"))
        {
            let Ok(event) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if event["event_type"] != "agent_session_started"
                || event["project"] != item.project
                || event["trace_id"] != trace
            {
                continue;
            }
            let payload = &event["payload"];
            let Some(id) =
                payload["session_id"].as_str().and_then(|s| uuid::Uuid::parse_str(s).ok())
            else {
                continue;
            };
            reports.push((id, payload["provider"].clone(), payload["access"].clone()));
        }
    }
    if reports.is_empty() {
        return Err("No linked agent sessions found".into());
    }
    Ok(reports
        .into_iter()
        .rev()
        .take(4)
        .map(|(id, provider, access)| {
            let path = logs.join(format!("{id}.jsonl"));
            let report =
                lines(&path).ok().and_then(|lines| lines.filter_map(|s| final_text(&s)).last());
            format!(
                "{provider} {access} {id}: {}",
                clip(report.as_deref().unwrap_or("Final report unavailable"), 1350)
            )
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

fn lines(file: &std::path::Path) -> Result<impl Iterator<Item = String>, String> {
    use std::io::{BufRead, BufReader};
    let reader = foundry_sdk::files::open(file).map_err(|_| "Log unavailable")?;
    Ok(BufReader::new(reader).lines().map_while(Result::ok))
}

fn final_text(line: &str) -> Option<String> {
    let v = serde_json::from_str::<Value>(line).ok()?;
    match v["type"].as_str()? {
        "result" => v["result"].as_str().map(String::from),
        "item.completed" if v["item"]["type"] == "agent_message" => {
            v["item"]["text"].as_str().map(String::from)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use foundry_sdk::{files, work_item::WorkItemState};
    use std::fmt::Write;
    #[test]
    fn reports_are_bound_to_the_work_trace_and_exclude_tool_output() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let mut item = crate::service::tests::ledger_item(
            "id",
            "sample",
            WorkItemState::Landed,
            1,
            Some(2),
            Some(3),
        );
        item.trace_id = Some("trace-a".into());
        let mut events = String::new();
        for (index, project, trace) in [
            (1, "sample", "trace-a"),
            (2, "sample", "trace-a"),
            (3, "other", "trace-a"),
            (4, "sample", "trace-b"),
        ] {
            let id = uuid::Uuid::from_u128(index).to_string();
            writeln!(events,"{}",json!({"event_type":"agent_session_started","project":project,"trace_id":trace,"payload":{"session_id":id}})).unwrap();
            let line = if index == 1 {
                json!({"type":"result","result":"Claude review"})
            } else {
                json!({"type":"item.completed","item":{"type":"agent_message","text":format!("Codex {index}")}})
            };
            files::write(
                dir.path().join(format!("{id}.jsonl")),
                format!("{{\"type\":\"tool_result\",\"result\":\"ignored\"}}\n{line}\n"),
            )
            .unwrap();
        }
        files::write(dir.path().join(item.submitted_at.format("%Y-%m.jsonl")), events).unwrap();
        let reports = session_reports(&item, dir.path(), dir.path()).unwrap();
        assert!(reports.contains("Claude review") && reports.contains("Codex 2"));
        assert!(
            !reports.contains("ignored")
                && !reports.contains("Codex 3")
                && !reports.contains("Codex 4")
        );
    }
}
