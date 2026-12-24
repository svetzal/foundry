use foundry_sdk::event::{Event, EventType};
use foundry_sdk::payload::{ProjectCompletedPayload, ProjectRunCompletedPayload};
use foundry_sdk::task_block::{BlockKind, TaskBlock};

/// Decides what follows a finished workflow of a project run: the iteration
/// that maintenance hands over to, or the end of the run.
///
/// Observer — sinks on the genuine per-project terminal events
/// (`ProjectIterationCompleted`, `ProjectMaintenanceCompleted`).
///
/// - A maintenance completion that carries `then_iterate` is not the end of
///   the run. The block emits that `ProjectIterationRequested`, inside a cycle
///   or not.
/// - Otherwise, when the trigger carries a `gather_id` (it descends from a
///   `FanOutMaintenance` scatter), the block emits a `ProjectRunCompleted` so
///   the cycle's gather can count this project's run.
/// - Otherwise the event is not for this block: the service layer completes a
///   standalone run.
///
/// Requesting the iteration here, in answer to the maintenance completion,
/// puts the maintenance commit first. `CommitAndPush` answers the same event,
/// and the engine runs every block an event matches before it dispatches
/// anything they emitted.
///
/// The "this project's run reached no work" terminals — validation failure or
/// no automation actions enabled — are emitted by `RouteProjectWorkflow`,
/// which already owns that decision. Between the two blocks every per-project
/// chain in a cycle emits exactly one `ProjectRunCompleted`.
pub struct CompleteProjectRun;

/// Whether `trigger` belongs to a per-project run inside a scattered
/// maintenance cycle.
///
/// A `gather_id` is present on every event descending from
/// `FanOutMaintenance`'s scatter and absent everywhere else, so it is the one
/// fact that distinguishes a cycle's per-project run from a standalone one.
/// Named here because it is both this block's `accepts()` predicate and the
/// condition under which the work-item ledger records a maintenance item: a
/// standalone run's `ProjectRunCompleted` is synthesized by the service layer
/// rather than emitted into the chain, so an item recorded for one would never
/// be settled.
pub(super) fn in_maintenance_cycle(trigger: &Event) -> bool {
    trigger.gather_id.is_some()
}

impl TaskBlock for CompleteProjectRun {
    task_block_meta! {
        name: "Complete Project Run",
        kind: Observer,
        sinks_on: [ProjectIterationCompleted, ProjectMaintenanceCompleted],
    }

    fn accepts(&self, trigger: &Event) -> bool {
        in_maintenance_cycle(trigger) || trigger.payload.get("then_iterate").is_some()
    }

    fn execute(&self, trigger: &Event) -> foundry_sdk::task_block::BlockFuture<'_> {
        let project = trigger.project.clone();
        let throttle = trigger.throttle;

        let p = parse_payload!(trigger, ProjectCompletedPayload);

        Box::pin(async move {
            if let Some(iteration) = p.then_iterate {
                tracing::info!(%project, "maintenance succeeded, continuing to iteration");
                return super::emit_result(
                    format!("{project}: maintenance succeeded, continuing to iteration"),
                    EventType::ProjectIterationRequested,
                    &project,
                    throttle,
                    &iteration,
                );
            }
            super::emit_result(
                format!("{project}: project run completed (success={})", p.success),
                EventType::ProjectRunCompleted,
                &project,
                throttle,
                &ProjectRunCompletedPayload {
                    success: p.success,
                    root_event_id: None,
                },
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use foundry_sdk::task_block::TaskBlock;
    use foundry_sdk::throttle::Throttle;

    fn terminal(event_type: EventType, success: bool, gather_id: Option<&str>) -> Event {
        Event::new(
            event_type,
            "alpha".to_string(),
            Throttle::Full,
            serde_json::json!({
                "project": "alpha",
                "success": success,
                "summary": "done",
                "workflow": "iterate",
            }),
        )
        .with_gather_id(gather_id.map(str::to_string))
    }

    assert_block_meta!(
        CompleteProjectRun,
        kind: Observer,
        sinks_on: [ProjectIterationCompleted, ProjectMaintenanceCompleted],
    );

    #[test]
    fn accepts_returns_false_when_outside_cycle() {
        let trigger = terminal(EventType::ProjectIterationCompleted, true, None);
        assert!(!CompleteProjectRun.accepts(&trigger));
    }

    #[test]
    fn accepts_returns_true_when_in_cycle() {
        let trigger = terminal(EventType::ProjectIterationCompleted, true, Some("gth_x"));
        assert!(CompleteProjectRun.accepts(&trigger));
    }

    #[tokio::test]
    async fn emits_project_run_completed_when_in_a_cycle() {
        let trigger = terminal(EventType::ProjectIterationCompleted, true, Some("gth_x"));
        let result = CompleteProjectRun.execute(&trigger).await.unwrap();

        assert!(result.success);
        assert_eq!(result.events.len(), 1);
        let emitted = &result.events[0];
        assert_eq!(emitted.event_type, EventType::ProjectRunCompleted);
        assert_eq!(emitted.project, "alpha");
        let payload: ProjectRunCompletedPayload = emitted.parse_payload().unwrap();
        assert!(payload.success);
    }

    #[tokio::test]
    async fn maintenance_with_an_iteration_to_follow_requests_it_instead_of_completing() {
        for gather_id in [Some("gth_x"), None] {
            let mut trigger = terminal(EventType::ProjectMaintenanceCompleted, true, gather_id);
            trigger.payload["then_iterate"] = serde_json::json!({
                "project": "alpha", "workflow": "iterate", "agent_provider": "codex",
            });
            assert!(CompleteProjectRun.accepts(&trigger));
            let result = CompleteProjectRun.execute(&trigger).await.unwrap();

            assert_eq!(result.events.len(), 1, "the run is not complete yet");
            let emitted = &result.events[0];
            assert_eq!(emitted.event_type, EventType::ProjectIterationRequested);
            assert_eq!(emitted.payload["workflow"], "iterate");
            assert_eq!(emitted.payload["agent_provider"], "codex");
        }
    }

    #[tokio::test]
    async fn propagates_a_failed_terminal_as_an_unsuccessful_run() {
        let trigger = terminal(EventType::ProjectMaintenanceCompleted, false, Some("gth_x"));
        let result = CompleteProjectRun.execute(&trigger).await.unwrap();

        assert_eq!(result.events.len(), 1);
        let payload: ProjectRunCompletedPayload = result.events[0].parse_payload().unwrap();
        assert!(!payload.success);
    }
}
