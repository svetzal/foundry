use foundry_sdk::event::{Event, EventType};
use foundry_sdk::gates::GateResult;
use foundry_sdk::gateway::AgentFailureMetadata;
use foundry_sdk::loop_context::has_loop_context;
use foundry_sdk::payload::{
    ChainContext, GateVerificationCompletedPayload, LoopContext, ProjectCompletedPayload,
    ProjectIterationRequestedPayload, RetryRequestedPayload,
};
use foundry_sdk::task_block::{BlockKind, TaskBlock, TaskBlockResult};
use foundry_sdk::throttle::Throttle;
use foundry_sdk::workflow::WorkflowType;

use super::TriggerContext;

/// Routes gate verification results to the appropriate terminal event or retry.
///
/// Observer — sinks on `GateVerificationCompleted`.
///
/// Routing logic:
/// - All required gates passed → emit completion event with `success: true`
/// - Failed and `retry_count < 3` → emit `RetryRequested` with incremented
///   `retry_count` and failure context
/// - Failed and retries exhausted → emit completion event with `success: false`
/// - Failed with `needs_review` set (Foundry's own post-agent checks, e.g. the
///   agent pushed directly) → emit completion event with `success: false` and
///   the review reason, without retrying
///
/// A maintain run that passes and was asked to iterate afterwards
/// (`actions.iterate`) says so in its completion event (`then_iterate`).
/// `CompleteProjectRun` then requests the iteration. A failed maintain run
/// never does.
///
/// Loop awareness: when `loop_context` is present in the payload and the
/// workflow is `iterate`, emits `InnerIterationCompleted` instead of
/// `ProjectIterationCompleted`. This allows the strategic loop controller
/// to decide whether to continue iterating.
pub struct RouteGateResult;

impl TaskBlock for RouteGateResult {
    task_block_meta! {
        name: "Route Gate Result",
        kind: Observer,
        sinks_on: [GateVerificationCompleted],
    }

    fn accepts(&self, trigger: &Event) -> bool {
        WorkflowType::from_payload(&trigger.payload) != WorkflowType::Task
    }

    fn execute(&self, trigger: &Event) -> foundry_sdk::task_block::BlockFuture<'_> {
        let TriggerContext {
            project,
            throttle,
            payload,
            ..
        } = TriggerContext::from_trigger(trigger);

        let p = parse_payload!(trigger, GateVerificationCompletedPayload);
        let required_passed = p.required_passed;
        let retry_count = p.retry_count;
        let results = p.results;
        let execution_output = p.execution_output;
        let failure = p.failure;
        let context = p.context;

        Box::pin(async move {
            let workflow = WorkflowType::from_payload(&payload);
            let in_loop = has_loop_context(&payload);

            let completion_event_type = if workflow == WorkflowType::Maintain {
                EventType::ProjectMaintenanceCompleted
            } else if in_loop {
                // Inside a nested loop — emit InnerIterationCompleted so the
                // strategic loop controller can decide whether to continue.
                EventType::InnerIterationCompleted
            } else {
                EventType::ProjectIterationCompleted
            };

            let result = if required_passed {
                handle_gates_passed(&project, workflow, completion_event_type, &context, throttle)
            } else {
                handle_retry_or_exhaustion(RetryDecision {
                    project: &project,
                    workflow,
                    completion_event_type,
                    retry_count,
                    results: &results,
                    execution_output,
                    failure,
                    context,
                    throttle,
                })
            };

            Ok(result)
        })
    }
}

fn handle_gates_passed(
    project: &str,
    workflow: WorkflowType,
    completion_event_type: foundry_sdk::event::EventType,
    context: &LoopContext,
    throttle: foundry_sdk::throttle::Throttle,
) -> TaskBlockResult {
    tracing::info!(project = %project, workflow = %workflow, "all required gates passed");

    // Carry loop_context forward into the completion event so downstream blocks can see it
    let loop_context = context.loop_context.clone();
    let events = vec![super::event_from_infallible_payload(
        completion_event_type,
        project,
        throttle,
        &ProjectCompletedPayload {
            project: project.to_string(),
            success: true,
            summary: "all required gates passed".to_string(),
            workflow: workflow.to_string(),
            loop_context,
            changes: None,
            then_iterate: iteration_to_follow(project, workflow, context),
            failure: AgentFailureMetadata::default(),
        },
    )];

    TaskBlockResult::success(format!("{project}: all required gates passed"), events)
}

/// The iteration a successful maintain run hands over to, when the run was
/// asked for one. It keeps the run's agent provider choices.
fn iteration_to_follow(
    project: &str,
    workflow: WorkflowType,
    context: &LoopContext,
) -> Option<Box<ProjectIterationRequestedPayload>> {
    let iterate = context
        .actions
        .as_ref()
        .and_then(|a| a.get("iterate"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    (workflow == WorkflowType::Maintain && iterate).then(|| {
        Box::new(ProjectIterationRequestedPayload {
            project: project.to_string(),
            workflow: WorkflowType::Iterate.to_string(),
            chain: ChainContext {
                agent_provider: context.agent_provider.clone(),
                providers: context.providers,
                ..Default::default()
            },
            ..Default::default()
        })
    })
}

struct RetryDecision<'a> {
    project: &'a str,
    workflow: WorkflowType,
    completion_event_type: EventType,
    retry_count: u64,
    results: &'a [GateResult],
    execution_output: Option<String>,
    failure: foundry_sdk::gateway::AgentFailureMetadata,
    context: LoopContext,
    throttle: Throttle,
}

fn handle_retry_or_exhaustion(decision: RetryDecision<'_>) -> TaskBlockResult {
    let RetryDecision {
        project,
        workflow,
        completion_event_type,
        retry_count,
        results,
        execution_output,
        failure,
        context,
        throttle,
    } = decision;
    let max_retries: u64 = 3;
    let stop = |summary: String, failure| StoppedRun {
        project,
        workflow,
        completion_event_type: completion_event_type.clone(),
        throttle,
        summary,
        failure,
    };
    if let Some(reason) = failure.needs_review.clone() {
        tracing::warn!(project = %project, %reason, "run needs review; skipping retries");
        return stop(reason, failure).into_result(context);
    }
    if failure.is_terminal_provider_failure() {
        tracing::warn!(
            project = %project,
            retry_count = retry_count,
            summary = %failure.stop_summary(),
            "terminal agent/provider failure detected; skipping retries"
        );
        return stop(failure.stop_summary(), failure).into_result(context);
    }

    if retry_count < max_retries {
        let failure_context = build_failure_context(results);
        tracing::info!(
            project = %project,
            retry_count = retry_count,
            "gates failed, requesting retry"
        );

        #[allow(
            clippy::expect_used,
            reason = "RetryRequestedPayload is infallibly serializable (Payload Conventions, AGENTS.md)"
        )]
        return super::emit_event_result(
            format!("{project}: gates failed, retry {}/{max_retries} requested", retry_count + 1),
            false,
            EventType::RetryRequested,
            project,
            throttle,
            &RetryRequestedPayload {
                project: project.to_string(),
                workflow: workflow.to_string(),
                retry_count: retry_count + 1,
                failure_context,
                prior_execution_output: execution_output,
                context,
            },
        )
        .expect("RetryRequestedPayload is infallibly serializable");
    }

    tracing::warn!(
        project = %project,
        retry_count = retry_count,
        "gates failed, retries exhausted"
    );
    stop(format!("gates failed after {retry_count} retries"), failure).into_result(context)
}

/// A run that ends failed without another attempt.
struct StoppedRun<'a> {
    project: &'a str,
    workflow: WorkflowType,
    completion_event_type: EventType,
    throttle: Throttle,
    summary: String,
    failure: AgentFailureMetadata,
}

impl StoppedRun<'_> {
    fn into_result(self, context: LoopContext) -> TaskBlockResult {
        let project = self.project;
        #[allow(
            clippy::expect_used,
            reason = "ProjectCompletedPayload is infallibly serializable (Payload Conventions, AGENTS.md)"
        )]
        super::emit_event_result(
            format!("{project}: {}", self.summary),
            false,
            self.completion_event_type,
            project,
            self.throttle,
            &ProjectCompletedPayload {
                project: project.to_string(),
                success: false,
                summary: self.summary,
                workflow: self.workflow.to_string(),
                loop_context: context.loop_context,
                changes: None,
                then_iterate: None,
                failure: self.failure,
            },
        )
        .expect("ProjectCompletedPayload is infallibly serializable")
    }
}

/// Build a summary of gate failures from the gate results slice.
fn build_failure_context(results: &[foundry_sdk::gates::GateResult]) -> String {
    let failures: Vec<String> = results
        .iter()
        .filter(|r| !r.passed)
        .map(|r| {
            let failure = if r.output.is_empty() {
                r.name.clone()
            } else {
                format!("{}: {}", r.name, r.output)
            };
            match crate::gate_runner::full_logs_note(&r.logs) {
                Some(note) => format!("{failure}\n({note})"),
                None => failure,
            }
        })
        .collect();

    if failures.is_empty() {
        "no specific failures identified".to_string()
    } else {
        failures.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use foundry_sdk::event::{Event, EventType};
    use foundry_sdk::task_block::TaskBlock;

    use super::RouteGateResult;

    fn verification_event(
        project: &str,
        required_passed: bool,
        retry_count: u64,
        workflow: &str,
    ) -> Event {
        test_event!(EventType::GateVerificationCompleted, project, {
            "project": project,
            "required_passed": required_passed,
            "all_passed": required_passed,
            "retry_count": retry_count,
            "workflow": workflow,
            "results": [
                {
                    "name": "fmt",
                    "command": "cargo fmt --check",
                    "passed": required_passed,
                    "required": true,
                    "output": if required_passed { "" } else { "formatting error" },
                    "exit_code": i32::from(!required_passed),
                }
            ],
        })
    }

    fn terminal_failure_event(project: &str, workflow: &str) -> Event {
        test_event!(EventType::GateVerificationCompleted, project, {
            "project": project,
            "required_passed": false,
            "all_passed": false,
            "retry_count": 0,
            "workflow": workflow,
            "results": [
                {
                    "name": "agent_execution",
                    "command": "",
                    "passed": false,
                    "required": true,
                    "output": "agent account limit reached",
                    "exit_code": 1,
                }
            ],
            "api_error_status": 429,
            "failure_kind": "account_limit",
            "terminal": true,
            "message": "You've hit your monthly spend limit - raise it at claude.ai/settings/usage",
        })
    }

    assert_block_meta!(
        RouteGateResult,
        kind: Observer,
        sinks_on: [GateVerificationCompleted],
    );

    // --- iterate workflow ---

    #[tokio::test]
    async fn iterate_all_passed_emits_completion() {
        let trigger = verification_event("my-project", true, 0, "iterate");
        let result = RouteGateResult.execute(&trigger).await.unwrap();

        assert!(result.success);
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].event_type, EventType::ProjectIterationCompleted);
        assert_eq!(result.events[0].payload["success"], true);
    }

    #[tokio::test]
    async fn iterate_failed_with_retries_remaining_emits_retry() {
        let trigger = verification_event("my-project", false, 1, "iterate");
        let result = RouteGateResult.execute(&trigger).await.unwrap();

        assert!(!result.success);
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].event_type, EventType::RetryRequested);
        assert_eq!(result.events[0].payload["retry_count"], 2);
        assert_eq!(result.events[0].payload["workflow"], "iterate");
    }

    #[tokio::test]
    async fn iterate_failed_retries_exhausted_emits_failure() {
        let trigger = verification_event("my-project", false, 3, "iterate");
        let result = RouteGateResult.execute(&trigger).await.unwrap();

        assert!(!result.success);
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].event_type, EventType::ProjectIterationCompleted);
        assert_eq!(result.events[0].payload["success"], false);
    }

    #[tokio::test]
    async fn terminal_provider_failure_emits_completion_without_retry() {
        let trigger = terminal_failure_event("my-project", "iterate");
        let result = RouteGateResult.execute(&trigger).await.unwrap();

        assert!(!result.success);
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].event_type, EventType::ProjectIterationCompleted);
        assert_eq!(result.events[0].payload["success"], false);
        assert_eq!(result.events[0].payload["failure_kind"], "account_limit");
        assert_eq!(result.events[0].payload["terminal"], true);
        assert_eq!(
            result.events[0].payload["summary"],
            "agent account limit reached; workflow stopped"
        );
    }

    #[tokio::test]
    async fn a_run_that_needs_review_stops_without_retry() {
        let reason = "needs review: agent pushed directly to origin/main before Foundry's checks";
        let trigger = test_event!(EventType::GateVerificationCompleted, "mojentic-kt", {
            "project": "mojentic-kt",
            "required_passed": false,
            "all_passed": false,
            "retry_count": 0,
            "workflow": "maintain",
            "results": [],
            "needs_review": reason,
        });
        let result = RouteGateResult.execute(&trigger).await.unwrap();

        assert!(!result.success);
        assert_eq!(result.events.len(), 1, "no RetryRequested: a retry cannot undo a push");
        assert_eq!(result.events[0].event_type, EventType::ProjectMaintenanceCompleted);
        assert_eq!(result.events[0].payload["success"], false);
        assert_eq!(result.events[0].payload["summary"], reason);
        assert_eq!(result.events[0].payload["needs_review"], reason);
    }

    // --- maintain workflow ---

    #[tokio::test]
    async fn maintain_all_passed_emits_completion() {
        let trigger = verification_event("my-project", true, 0, "maintain");
        let result = RouteGateResult.execute(&trigger).await.unwrap();

        assert!(result.success);
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].event_type, EventType::ProjectMaintenanceCompleted);
        assert_eq!(result.events[0].payload["success"], true);
    }

    #[tokio::test]
    async fn maintain_failed_with_retries_remaining_emits_retry() {
        let trigger = verification_event("my-project", false, 0, "maintain");
        let result = RouteGateResult.execute(&trigger).await.unwrap();

        assert!(!result.success);
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].event_type, EventType::RetryRequested);
        assert_eq!(result.events[0].payload["retry_count"], 1);
        assert_eq!(result.events[0].payload["workflow"], "maintain");
    }

    #[tokio::test]
    async fn maintain_failed_retries_exhausted_emits_failure() {
        let trigger = verification_event("my-project", false, 3, "maintain");
        let result = RouteGateResult.execute(&trigger).await.unwrap();

        assert!(!result.success);
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].event_type, EventType::ProjectMaintenanceCompleted);
        assert_eq!(result.events[0].payload["success"], false);
    }

    fn verification_with_actions(
        workflow: &str,
        required_passed: bool,
        retry_count: u64,
        actions: &serde_json::Value,
    ) -> Event {
        test_event!(EventType::GateVerificationCompleted, "my-project", {
            "project": "my-project",
            "required_passed": required_passed,
            "all_passed": required_passed,
            "retry_count": retry_count,
            "workflow": workflow,
            "actions": actions,
            "agent_provider": "codex",
            "results": [],
        })
    }

    #[tokio::test]
    async fn maintain_success_hands_over_to_the_iteration_it_was_asked_for() {
        let trigger =
            verification_with_actions("maintain", true, 1, &serde_json::json!({"iterate": true}));
        let result = RouteGateResult.execute(&trigger).await.unwrap();

        assert_eq!(result.events.len(), 1);
        let completed = &result.events[0];
        assert_eq!(completed.event_type, EventType::ProjectMaintenanceCompleted);
        assert_eq!(completed.payload["then_iterate"]["workflow"], "iterate");
        assert_eq!(completed.payload["then_iterate"]["agent_provider"], "codex");
    }

    #[tokio::test]
    async fn maintain_failure_hands_over_to_nothing() {
        let trigger =
            verification_with_actions("maintain", false, 3, &serde_json::json!({"iterate": true}));
        let result = RouteGateResult.execute(&trigger).await.unwrap();

        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].event_type, EventType::ProjectMaintenanceCompleted);
        assert_eq!(result.events[0].payload["success"], false);
        assert!(result.events[0].payload.get("then_iterate").is_none());
    }

    #[tokio::test]
    async fn a_maintain_retry_keeps_the_iteration_it_was_asked_for() {
        let trigger =
            verification_with_actions("maintain", false, 0, &serde_json::json!({"iterate": true}));
        let result = RouteGateResult.execute(&trigger).await.unwrap();

        assert_eq!(result.events[0].event_type, EventType::RetryRequested);
        assert_eq!(result.events[0].payload["actions"]["iterate"], true);
        assert_eq!(result.events[0].payload["agent_provider"], "codex");
    }

    #[tokio::test]
    async fn iterate_success_never_starts_maintenance() {
        let actions = serde_json::json!({"iterate": true, "maintain": true});
        let trigger = verification_with_actions("iterate", true, 0, &actions);
        let result = RouteGateResult.execute(&trigger).await.unwrap();

        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].event_type, EventType::ProjectIterationCompleted);
        assert!(result.events[0].payload.get("then_iterate").is_none());
    }

    // --- loop-aware behaviour ---

    fn verification_event_with_loop_context(
        project: &str,
        required_passed: bool,
        retry_count: u64,
        workflow: &str,
    ) -> Event {
        test_event!(EventType::GateVerificationCompleted, project, {
            "project": project,
            "required_passed": required_passed,
            "all_passed": required_passed,
            "retry_count": retry_count,
            "workflow": workflow,
            "results": [],
            "loop_context": {
                "strategic": { "iteration": 1, "max": 5 }
            },
            "actions": { "maintain": true },
        })
    }

    #[tokio::test]
    async fn iterate_with_loop_context_emits_inner_iteration_completed() {
        let trigger = verification_event_with_loop_context("my-project", true, 0, "iterate");
        let result = RouteGateResult.execute(&trigger).await.unwrap();

        assert!(result.success);
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].event_type, EventType::InnerIterationCompleted);
        assert_eq!(result.events[0].payload["success"], true);
        // loop_context should be forwarded
        assert!(result.events[0].payload.get("loop_context").is_some());
    }

    #[tokio::test]
    async fn iterate_with_loop_context_failed_retries_exhausted() {
        let trigger = verification_event_with_loop_context("my-project", false, 3, "iterate");
        let result = RouteGateResult.execute(&trigger).await.unwrap();

        assert!(!result.success);
        assert_eq!(result.events.len(), 1);
        // Even on failure with exhausted retries, should use InnerIterationCompleted
        assert_eq!(result.events[0].event_type, EventType::InnerIterationCompleted);
        assert_eq!(result.events[0].payload["success"], false);
    }

    #[tokio::test]
    async fn maintain_with_loop_context_still_uses_maintenance_completed() {
        let trigger = verification_event_with_loop_context("my-project", true, 0, "maintain");
        let result = RouteGateResult.execute(&trigger).await.unwrap();

        // Maintenance workflow is not nested — still uses ProjectMaintenanceCompleted
        assert!(result.success);
        assert_eq!(result.events[0].event_type, EventType::ProjectMaintenanceCompleted);
    }

    #[tokio::test]
    async fn failure_context_includes_gate_output() {
        let trigger = verification_event("my-project", false, 0, "iterate");
        let result = RouteGateResult.execute(&trigger).await.unwrap();

        let context = result.events[0]
            .payload
            .get("failure_context")
            .and_then(serde_json::Value::as_str)
            .unwrap();
        assert!(context.contains("formatting error"));
    }
}
