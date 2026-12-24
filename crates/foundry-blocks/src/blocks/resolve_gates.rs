use std::sync::{Arc, RwLock};

use foundry_sdk::event::{Event, EventType};
use foundry_sdk::gateway::AgentFailureMetadata;
use foundry_sdk::payload::{
    CharterCheckCompletedPayload, GateResolutionCompletedPayload, ProjectCompletedPayload,
};
use foundry_sdk::registry::Registry;
use foundry_sdk::task_block::{BlockKind, TaskBlock, TaskBlockResult};

use super::TriggerContext;

/// Reads `.hone-gates.json` from the project directory and emits `GateResolutionCompleted`
/// with the gate definitions and workflow type.
///
/// Observer — sinks on `CharterCheckCompleted`, `ProjectMaintenanceRequested`, and `ValidationRequested`.
/// For iterate workflow: triggered by `CharterCheckCompleted` (checks `success=true`).
/// For maintain/validate workflows: triggered directly by request events.
pub struct ResolveGates {
    registry: Arc<RwLock<Registry>>,
}

impl ResolveGates {
    pub fn new(registry: Arc<RwLock<Registry>>) -> Self {
        Self { registry }
    }
}

/// Build the result for a failed charter check.
///
/// For the `iterate` workflow, emits `ProjectIterationCompleted { success: false }` so
/// the trace has a truthful terminal event.  Other workflows (prompt, validate) have no
/// matching terminal event type, so the chain stops silently for those.
fn charter_failure_result(
    project: &str,
    workflow: &str,
    throttle: foundry_sdk::throttle::Throttle,
) -> TaskBlockResult {
    tracing::info!(%project, %workflow, "charter check failed, skipping gate resolution");
    if workflow == "iterate" {
        #[allow(
            clippy::expect_used,
            reason = "ProjectCompletedPayload is infallibly serializable (Payload Conventions, AGENTS.md)"
        )]
        return super::emit_event_result(
            format!("{project}: charter check failed, no gates to resolve"),
            false,
            EventType::ProjectIterationCompleted,
            project,
            throttle,
            &ProjectCompletedPayload {
                project: project.to_string(),
                success: false,
                summary: "charter check failed".to_string(),
                workflow: workflow.to_string(),
                loop_context: None,
                changes: None,
                then_iterate: None,
                failure: AgentFailureMetadata::default(),
            },
        )
        .expect("ProjectCompletedPayload is infallibly serializable");
    }
    TaskBlockResult::success(
        format!("{project}: charter check failed, no gates to resolve"),
        vec![],
    )
}

/// Build the result for a gate file that exists but cannot be read.
///
/// The maintain and iterate workflows end here with their failed completion
/// event, so the project run ends too. The other workflows have no completion
/// event of this shape and propagate the error.
fn gates_unreadable_result(
    project: &str,
    workflow: &str,
    throttle: foundry_sdk::throttle::Throttle,
    error: anyhow::Error,
) -> anyhow::Result<TaskBlockResult> {
    let completion = match workflow {
        "maintain" => EventType::ProjectMaintenanceCompleted,
        "iterate" => EventType::ProjectIterationCompleted,
        _ => return Err(error),
    };
    tracing::error!(%project, %workflow, error = %format!("{error:#}"), "gates could not be resolved");
    let summary = format!("gates could not be resolved: {error:#}");
    super::emit_event_result(
        format!("{project}: {summary}"),
        false,
        completion,
        project,
        throttle,
        &ProjectCompletedPayload {
            project: project.to_string(),
            success: false,
            summary,
            workflow: workflow.to_string(),
            loop_context: None,
            changes: None,
            then_iterate: None,
            failure: AgentFailureMetadata::default(),
        },
    )
}

/// Build the result for a `CharterCheckCompleted` trigger whose payload could
/// not be parsed.
///
/// This is a distinct fault from a genuine charter-check failure (`success:
/// false` in a well-formed payload) — it means the event itself is malformed,
/// not that the charter check ran and failed. The workflow is unknowable
/// without a parsed payload, so this defaults to `iterate` (matching the
/// pre-existing default for a missing payload) but the summary and result
/// text name the parse fault explicitly so it is never mistaken for a real
/// "charter check failed" verdict.
fn charter_payload_unreadable_result(
    project: &str,
    throttle: foundry_sdk::throttle::Throttle,
    error: &str,
) -> TaskBlockResult {
    tracing::warn!(%project, error, "charter-check-completed payload unreadable, skipping gate resolution");
    #[allow(
        clippy::expect_used,
        reason = "ProjectCompletedPayload is infallibly serializable (Payload Conventions, AGENTS.md)"
    )]
    super::emit_event_result(
        format!("{project}: charter-check-completed payload unreadable: {error}"),
        false,
        EventType::ProjectIterationCompleted,
        project,
        throttle,
        &ProjectCompletedPayload {
            project: project.to_string(),
            success: false,
            summary: format!("payload unreadable: {error}"),
            workflow: "iterate".to_string(),
            loop_context: None,
            changes: None,
            then_iterate: None,
            failure: AgentFailureMetadata::default(),
        },
    )
    .expect("ProjectCompletedPayload is infallibly serializable")
}

impl TaskBlock for ResolveGates {
    task_block_meta! {
        name: "Resolve Gates",
        kind: Observer,
        sinks_on: [CharterCheckCompleted, ProjectMaintenanceRequested, ValidationRequested],
    }

    fn execute(&self, trigger: &Event) -> foundry_sdk::task_block::BlockFuture<'_> {
        let TriggerContext {
            project,
            throttle,
            payload,
            ..
        } = TriggerContext::from_trigger(trigger);
        let event_type = trigger.event_type.clone();

        // Parse typed payload for CharterCheckCompleted before entering the async block.
        // A parse failure is a distinct fault from a genuine charter-check
        // failure — keep the `Result` so the two are never conflated below.
        let charter_payload = if event_type == EventType::CharterCheckCompleted {
            Some(trigger.parse_payload::<CharterCheckCompletedPayload>())
        } else {
            None
        };

        let entry = require_project!(self, project);

        Box::pin(async move {
            // CharterCheckCompleted: only proceed if charter passed.
            if event_type == EventType::CharterCheckCompleted {
                match &charter_payload {
                    Some(Err(e)) => {
                        return Ok(charter_payload_unreadable_result(
                            &project,
                            throttle,
                            &e.to_string(),
                        ));
                    }
                    Some(Ok(p)) if !p.success => {
                        return Ok(charter_failure_result(&project, &p.workflow, throttle));
                    }
                    _ => {}
                }
            }

            // Payload workflow overrides the event-type default — this allows
            // the prompt formation to carry workflow="prompt" through CharterCheckCompleted.
            let workflow = if event_type == EventType::CharterCheckCompleted {
                charter_payload
                    .and_then(Result::ok)
                    .map_or_else(|| "iterate".to_string(), |p| p.workflow)
            } else {
                match event_type {
                    EventType::ProjectMaintenanceRequested => "maintain".to_string(),
                    EventType::ValidationRequested => "validate".to_string(),
                    _ => "unknown".to_string(),
                }
            };

            let project_path = std::path::Path::new(&entry.path);
            let gates = match crate::gate_file::read_gates(project_path) {
                Ok(gates) => gates,
                Err(error) => {
                    return gates_unreadable_result(&project, &workflow, throttle, error);
                }
            };

            let gates_json: Vec<serde_json::Value> = gates
                .iter()
                .map(|g| {
                    let mut val = serde_json::json!({
                        "name": g.name,
                        "command": g.command,
                        "required": g.required,
                    });
                    if let Some(timeout) = g.timeout {
                        val["timeout_secs"] = serde_json::json!(timeout.as_secs());
                    }
                    if let Some(fix_command) = &g.fix_command {
                        val["fix_command"] = serde_json::json!(fix_command);
                    }
                    val
                })
                .collect();

            tracing::info!(
                project = %project,
                workflow = workflow,
                gate_count = gates.len(),
                "gates resolved"
            );

            let chain = foundry_sdk::payload::ChainContext::extract_from(&payload);
            super::emit_result(
                format!("{project}: resolved {} gates for {workflow} workflow", gates.len()),
                EventType::GateResolutionCompleted,
                &project,
                throttle,
                &GateResolutionCompletedPayload {
                    project: project.clone(),
                    workflow: workflow.clone(),
                    gates: serde_json::json!(gates_json),
                    chain,
                },
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, RwLock};

    use foundry_sdk::event::{Event, EventType};
    use foundry_sdk::registry::Registry;
    use foundry_sdk::task_block::TaskBlock;
    use foundry_sdk::throttle::Throttle;

    use super::super::test_helpers;
    use super::ResolveGates;

    assert_block_meta!(
        ResolveGates::new(Arc::new(RwLock::new(Registry { version: 2, projects: vec![] }))),
        kind: Observer,
        sinks_on: [CharterCheckCompleted, ProjectMaintenanceRequested, ValidationRequested],
    );

    #[tokio::test]
    async fn resolves_gates_from_file_on_charter_check_completed() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        foundry_sdk::files::write(
            dir.path().join(".hone-gates.json"),
            r#"{"gates":[{"name":"fmt","command":"cargo fmt --check","required":true}]}"#,
        )
        .unwrap();

        let registry =
            test_helpers::registry_with_project("my-project", dir.path().to_str().unwrap());
        let block = ResolveGates::new(registry);
        let trigger = Event::new(
            EventType::CharterCheckCompleted,
            "my-project".to_string(),
            Throttle::Full,
            serde_json::json!({"project": "my-project", "success": true}),
        );

        let result = block.execute(&trigger).await.unwrap();

        assert!(result.success);
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].event_type, EventType::GateResolutionCompleted);
        let gates = result.events[0].payload.get("gates").unwrap().as_array().unwrap();
        assert_eq!(gates.len(), 1);
        assert_eq!(gates[0]["name"], "fmt");
        assert_eq!(result.events[0].payload["workflow"], "iterate");
    }

    #[tokio::test]
    async fn charter_check_failed_emits_terminal_failure() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        foundry_sdk::files::write(
            dir.path().join(".hone-gates.json"),
            r#"{"gates":[{"name":"fmt","command":"cargo fmt --check","required":true}]}"#,
        )
        .unwrap();

        let registry =
            test_helpers::registry_with_project("my-project", dir.path().to_str().unwrap());
        let block = ResolveGates::new(registry);
        let trigger = Event::new(
            EventType::CharterCheckCompleted,
            "my-project".to_string(),
            Throttle::Full,
            serde_json::json!({"project": "my-project", "success": false}),
        );

        let result = block.execute(&trigger).await.unwrap();

        assert!(!result.success, "charter failure should produce a failing result");
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].event_type, EventType::ProjectIterationCompleted);
        assert_eq!(result.events[0].payload["success"], false);
    }

    #[tokio::test]
    async fn malformed_charter_check_payload_is_distinguishable_from_genuine_failure() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        foundry_sdk::files::write(
            dir.path().join(".hone-gates.json"),
            r#"{"gates":[{"name":"fmt","command":"cargo fmt --check","required":true}]}"#,
        )
        .unwrap();

        let registry =
            test_helpers::registry_with_project("my-project", dir.path().to_str().unwrap());
        let block = ResolveGates::new(registry);
        // "success" is a string, not a bool — parse_payload fails.
        let trigger = Event::new(
            EventType::CharterCheckCompleted,
            "my-project".to_string(),
            Throttle::Full,
            serde_json::json!({"project": "my-project", "success": "not-a-bool"}),
        );

        let result = block.execute(&trigger).await.unwrap();

        assert!(!result.success, "unreadable payload should still fail the block");
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].event_type, EventType::ProjectIterationCompleted);
        assert_eq!(result.events[0].payload["success"], false);
        let summary = result.events[0].payload["summary"].as_str().unwrap();
        assert!(
            summary.contains("payload unreadable"),
            "summary should name the parse fault, not read as a real charter failure: {summary}"
        );
        assert_ne!(summary, "charter check failed");
        assert!(result.summary.contains("payload unreadable"));
    }

    #[tokio::test]
    async fn missing_gates_file_emits_empty_gates() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let registry =
            test_helpers::registry_with_project("my-project", dir.path().to_str().unwrap());
        let block = ResolveGates::new(registry);
        let trigger = Event::new(
            EventType::ProjectMaintenanceRequested,
            "my-project".to_string(),
            Throttle::Full,
            serde_json::json!({"project": "my-project"}),
        );

        let result = block.execute(&trigger).await.unwrap();

        assert!(result.success);
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].event_type, EventType::GateResolutionCompleted);
        let gates = result.events[0].payload.get("gates").unwrap().as_array().unwrap();
        assert!(gates.is_empty(), "expected `gates` to be empty: {gates:?}");
        assert_eq!(result.events[0].payload["workflow"], "maintain");
    }

    #[tokio::test]
    async fn an_unreadable_gates_file_ends_maintenance_and_iteration_as_failed() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        foundry_sdk::files::write(dir.path().join(".hone-gates.json"), "not json").unwrap();
        let registry =
            test_helpers::registry_with_project("my-project", dir.path().to_str().unwrap());
        let block = ResolveGates::new(registry);
        let payload = serde_json::json!({
            "project": "my-project", "success": true, "actions": {"iterate": true},
        });

        for (request, completion) in [
            (EventType::ProjectMaintenanceRequested, EventType::ProjectMaintenanceCompleted),
            (EventType::CharterCheckCompleted, EventType::ProjectIterationCompleted),
        ] {
            let trigger =
                Event::new(request, "my-project".to_string(), Throttle::Full, payload.clone());
            let result = block.execute(&trigger).await.unwrap();

            assert!(!result.success);
            assert_eq!(result.events.len(), 1);
            assert_eq!(result.events[0].event_type, completion);
            assert_eq!(result.events[0].payload["success"], false);
            assert!(result.events[0].payload.get("then_iterate").is_none());
        }

        let validate = Event::new(
            EventType::ValidationRequested,
            "my-project".to_string(),
            Throttle::Full,
            payload,
        );
        assert!(block.execute(&validate).await.is_err());
    }

    #[tokio::test]
    async fn project_not_in_registry_returns_failure() {
        let block = ResolveGates::new(Arc::new(RwLock::new(Registry {
            version: 2,
            projects: vec![],
        })));
        test_helpers::assert_missing_project_fails(&block, EventType::CharterCheckCompleted).await;
    }

    #[tokio::test]
    async fn validation_requested_resolves_gates_with_validate_workflow() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        foundry_sdk::files::write(
            dir.path().join(".hone-gates.json"),
            r#"{"gates":[{"name":"fmt","command":"cargo fmt --check","required":true}]}"#,
        )
        .unwrap();

        let registry =
            test_helpers::registry_with_project("my-project", dir.path().to_str().unwrap());
        let block = ResolveGates::new(registry);
        let trigger = Event::new(
            EventType::ValidationRequested,
            "my-project".to_string(),
            Throttle::Full,
            serde_json::json!({"project": "my-project"}),
        );

        let result = block.execute(&trigger).await.unwrap();

        assert!(result.success);
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].event_type, EventType::GateResolutionCompleted);
        assert_eq!(result.events[0].payload["workflow"], "validate");
        let gates = result.events[0].payload.get("gates").unwrap().as_array().unwrap();
        assert_eq!(gates.len(), 1);
        assert_eq!(gates[0]["name"], "fmt");
    }

    #[tokio::test]
    async fn forwards_actions_from_trigger_payload() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        foundry_sdk::files::write(dir.path().join(".hone-gates.json"), r#"{"gates":[]}"#).unwrap();

        let registry =
            test_helpers::registry_with_project("my-project", dir.path().to_str().unwrap());
        let block = ResolveGates::new(registry);
        let trigger = Event::new(
            EventType::CharterCheckCompleted,
            "my-project".to_string(),
            Throttle::Full,
            serde_json::json!({"project": "my-project", "success": true, "actions": {"maintain": true}}),
        );

        let result = block.execute(&trigger).await.unwrap();

        assert!(result.success);
        let actions = result.events[0].payload.get("actions").unwrap();
        assert_eq!(actions["maintain"], true);
    }
}
