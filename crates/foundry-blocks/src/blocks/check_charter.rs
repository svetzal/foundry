use std::sync::{Arc, RwLock};

use foundry_sdk::event::{Event, EventType};
use foundry_sdk::payload::{
    ChainContext, CharterCheckCompletedPayload, ProjectIterationRequestedPayload,
};
use foundry_sdk::registry::Registry;
use foundry_sdk::task_block::{BlockKind, TaskBlock};

use super::TriggerContext;

/// Validates that a project has intent documentation before the iterate workflow proceeds.
///
/// Observer — sinks on `ProjectIterationRequested` and `ExecutionRequested`.
/// Emits `CharterCheckCompleted` with `success: true/false`.
/// If the charter check fails, the chain stops (`ResolveGates` checks for `success=true`).
///
/// As the task chain's entry, it declines a task dispatch that still awaits
/// admission (see [`super::work_ledger::awaits_admission`]): that root is for
/// the ledger to queue, and the chain runs from the started root the pacing
/// scheduler emits once the item may start.
pub struct CheckCharter {
    registry: Arc<RwLock<Registry>>,
}

impl CheckCharter {
    pub fn new(registry: Arc<RwLock<Registry>>) -> Self {
        Self { registry }
    }
}

fn not_strategic(trigger: &Event) -> bool {
    !trigger
        .parse_payload::<ProjectIterationRequestedPayload>()
        .ok()
        .and_then(|p| p.strategic)
        .unwrap_or(false)
}

impl TaskBlock for CheckCharter {
    task_block_meta! {
        name: "Check Charter",
        kind: Observer,
        sinks_on: [ProjectIterationRequested, ExecutionRequested],
    }

    fn accepts(&self, trigger: &Event) -> bool {
        not_strategic(trigger) && !super::work_ledger::awaits_admission(trigger, &self.registry)
    }

    fn execute(&self, trigger: &Event) -> foundry_sdk::task_block::BlockFuture<'_> {
        let TriggerContext {
            project,
            throttle,
            payload,
            ..
        } = TriggerContext::from_trigger(trigger);
        let event_type = trigger.event_type.clone();

        // Parse payload for strategic flag and workflow detection.
        let iter_payload = match trigger.parse_payload::<ProjectIterationRequestedPayload>() {
            Ok(p) => Some(p),
            Err(e) => {
                // Best-effort: this block sinks on multiple event types with different
                // payload shapes (ProjectIterationRequested and ExecutionRequested), so a
                // parse failure here just means the trigger is the other shape — routine,
                // not an error the caller needs to act on. Fall back to event-type-derived
                // workflow below, and log so unexpected drift is visible.
                tracing::debug!(
                    error = %e,
                    event_type = ?event_type,
                    "trigger payload did not match ProjectIterationRequestedPayload"
                );
                None
            }
        };

        // Derive workflow from typed payload if available; fall back to event type.
        let workflow = iter_payload.as_ref().map_or_else(
            || match event_type {
                EventType::ExecutionRequested => "prompt".to_string(),
                _ => "iterate".to_string(),
            },
            |p| p.workflow.clone(),
        );

        let entry = require_project!(self, project);

        Box::pin(async move {
            let project_path = std::path::Path::new(&entry.path);
            let result = crate::charter::check_charter(project_path);

            tracing::info!(
                project = %project,
                passed = result.passed,
                sources = ?result.sources,
                "charter check completed"
            );

            let sources_json: Vec<serde_json::Value> =
                result.sources.iter().map(|s| serde_json::json!(s)).collect();
            let chain = ChainContext::extract_from(&payload);
            super::emit_event_result(
                if result.passed {
                    format!("{project}: charter validated from {}", result.sources.join(", "))
                } else {
                    format!("{project}: charter check failed — {}", result.guidance)
                },
                result.passed,
                EventType::CharterCheckCompleted,
                &project,
                throttle,
                &CharterCheckCompletedPayload {
                    project: project.clone(),
                    success: result.passed,
                    sources: sources_json,
                    guidance: result.guidance.clone(),
                    workflow,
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
    use super::CheckCharter;

    assert_block_meta!(
        CheckCharter::new(Arc::new(RwLock::new(Registry { version: 2, projects: vec![] }))),
        kind: Observer,
        sinks_on: [ProjectIterationRequested, ExecutionRequested],
    );

    #[tokio::test]
    async fn passes_when_charter_exists() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        foundry_sdk::files::write(dir.path().join("CHARTER.md"), "a".repeat(100)).unwrap();

        let registry =
            test_helpers::registry_with_project("my-project", dir.path().to_str().unwrap());
        let block = CheckCharter::new(registry);
        let trigger = Event::new(
            EventType::ProjectIterationRequested,
            "my-project".to_string(),
            Throttle::Full,
            serde_json::json!({"project": "my-project"}),
        );

        let result = block.execute(&trigger).await.unwrap();

        assert!(result.success);
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].event_type, EventType::CharterCheckCompleted);
        assert_eq!(result.events[0].payload["success"], true);
    }

    #[tokio::test]
    async fn fails_when_no_charter() {
        let dir = foundry_sdk::test_support::MemoryDir::new();

        let registry =
            test_helpers::registry_with_project("my-project", dir.path().to_str().unwrap());
        let block = CheckCharter::new(registry);
        let trigger = Event::new(
            EventType::ProjectIterationRequested,
            "my-project".to_string(),
            Throttle::Full,
            serde_json::json!({"project": "my-project"}),
        );

        let result = block.execute(&trigger).await.unwrap();

        assert!(!result.success);
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].event_type, EventType::CharterCheckCompleted);
        assert_eq!(result.events[0].payload["success"], false);
    }

    #[tokio::test]
    async fn forwards_actions_from_payload() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        foundry_sdk::files::write(dir.path().join("CHARTER.md"), "a".repeat(100)).unwrap();

        let registry =
            test_helpers::registry_with_project("my-project", dir.path().to_str().unwrap());
        let block = CheckCharter::new(registry);
        let trigger = Event::new(
            EventType::ProjectIterationRequested,
            "my-project".to_string(),
            Throttle::Full,
            serde_json::json!({"project": "my-project", "actions": {"maintain": true}}),
        );

        let result = block.execute(&trigger).await.unwrap();

        let actions = result.events[0].payload.get("actions").unwrap();
        assert_eq!(actions["maintain"], true);
    }

    #[tokio::test]
    async fn project_not_in_registry_returns_failure() {
        let block = CheckCharter::new(Arc::new(RwLock::new(Registry {
            version: 2,
            projects: vec![],
        })));
        test_helpers::assert_missing_project_fails(&block, EventType::ProjectIterationRequested)
            .await;
    }

    #[test]
    fn accepts_returns_false_for_strategic_event() {
        let block = CheckCharter::new(Arc::new(RwLock::new(Registry {
            version: 2,
            projects: vec![],
        })));
        let trigger = Event::new(
            EventType::ProjectIterationRequested,
            "my-project".to_string(),
            Throttle::Full,
            serde_json::json!({"project": "my-project", "workflow": "iterate", "strategic": true}),
        );

        assert!(!block.accepts(&trigger), "should not accept strategic events");
    }

    #[test]
    fn accepts_returns_false_for_a_task_dispatch_that_awaits_admission() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let registry =
            test_helpers::registry_with_project("my-project", dir.path().to_str().unwrap());
        let block = CheckCharter::new(registry);
        let unadmitted = Event::new(
            EventType::ExecutionRequested,
            "my-project".to_string(),
            Throttle::Full,
            serde_json::json!({"project": "my-project", "workflow": "task", "prompt": "do it"}),
        );
        assert!(!block.accepts(&unadmitted), "the ledger queues it; the scheduler starts it");

        let mut started = unadmitted.clone();
        started.payload["admitted_work_item_id"] = serde_json::json!("wi_abc");
        assert!(block.accepts(&started), "the started root runs the chain");

        let mut dry_run = unadmitted.clone();
        dry_run.throttle = Throttle::DryRun;
        assert!(block.accepts(&dry_run), "a dry run admits nothing, so it is not held");

        let mut prompt = unadmitted.clone();
        prompt.payload["workflow"] = serde_json::json!("prompt");
        assert!(block.accepts(&prompt), "the prompt workflow is not paced");

        let mut unregistered = unadmitted;
        unregistered.project = "absent".to_string();
        unregistered.payload["project"] = serde_json::json!("absent");
        assert!(
            block.accepts(&unregistered),
            "an unregistered project is refused by the chain, as it always was"
        );
    }

    #[test]
    fn accepts_returns_true_for_non_strategic_event() {
        let block = CheckCharter::new(Arc::new(RwLock::new(Registry {
            version: 2,
            projects: vec![],
        })));
        let trigger = Event::new(
            EventType::ProjectIterationRequested,
            "my-project".to_string(),
            Throttle::Full,
            serde_json::json!({"project": "my-project"}),
        );

        assert!(block.accepts(&trigger), "should accept non-strategic events");
    }
}
