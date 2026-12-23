use std::path::PathBuf;
use std::sync::Arc;

use foundry_sdk::event::{Event, EventType};
use foundry_sdk::payload::MainBranchAuditedPayload;
use foundry_sdk::registry::Registry;
use foundry_sdk::task_block::{BlockKind, TaskBlock};

use crate::gateway::{AgentGateway, ProcessShellGateway, ShellGateway};

use super::{SimulatedSuccess, TriggerContext};

/// Decision outcome for a remediate-vulnerability trigger.
///
/// Centralises the `dirty` guard shared between `dry_run_events` and `execute`.
#[derive(Debug, PartialEq)]
enum RemediateDecision {
    /// Main branch is clean — nothing to remediate.
    SkipClean,
    /// Main branch is dirty; CVE identifier extracted from payload (or "unknown").
    Proceed { cve: String },
}

/// Evaluate the trigger and decide what `RemediateVulnerability` should do.
fn decide_remediate(trigger: &Event) -> RemediateDecision {
    let p = match trigger.parse_payload::<MainBranchAuditedPayload>() {
        Ok(p) => Some(p),
        Err(e) => {
            // Best-effort: an unparseable MainBranchAuditedPayload is treated as
            // "assume dirty" (see is_none_or below), the same conservative default
            // as the previous .ok() behaviour; log so unexpected payload drift is visible.
            tracing::debug!(error = %e, "failed to parse MainBranchAuditedPayload in decide_remediate");
            None
        }
    };
    let dirty = p.as_ref().is_none_or(|p| p.dirty);
    if !dirty {
        return RemediateDecision::SkipClean;
    }
    let cve = p.as_ref().map_or("unknown", |p| p.cve.as_str()).to_string();
    RemediateDecision::Proceed { cve }
}

/// The CVE `RemediateVulnerability` will remediate on `trigger`, or `None`
/// when it will not run at all.
///
/// This is the block's `accepts()` predicate, named so the work-item ledger
/// can record a remediation item exactly when — and only when — a remediation
/// actually runs. Sharing it rather than re-deriving the `dirty` guard is what
/// keeps the ledger from opening an item no terminal will ever settle.
pub(super) fn remediation_target(trigger: &Event) -> Option<String> {
    match decide_remediate(trigger) {
        RemediateDecision::SkipClean => None,
        RemediateDecision::Proceed { cve } => Some(cve),
    }
}

agent_execution_block! {
    /// Attempts to fix a vulnerability on the main branch.
    /// Mutator — simulated success at `dry_run`.
    ///
    /// Self-filters: only acts when `dirty=true` in the trigger payload.
    ///
    /// Uses `AgentGateway` with `Coding` capability and `Full` access to fix
    /// the vulnerable dependency. The session runs with pushing disabled and
    /// between `run_guard`'s checks: an agent that suppresses the advisory
    /// instead of upgrading, or pushes its own commits, fails the remediation
    /// with `needs_review`, so `Commit and Push` keeps its commits local and
    /// no release follows.
    pub struct RemediateVulnerability
}

impl SimulatedSuccess for RemediateVulnerability {
    type Outcome = Option<String>;

    fn simulate(&self, trigger: &Event) -> Option<String> {
        remediation_target(trigger)
    }

    fn success_events(&self, trigger: &Event, outcome: &Option<String>) -> Vec<Event> {
        match outcome {
            None => vec![],
            Some(cve) => super::dry_run_remediation_event(trigger, Some(cve.clone()), None),
        }
    }
}

impl TaskBlock for RemediateVulnerability {
    task_block_meta! {
        name: "Remediate Vulnerability",
        kind: Mutator,
        sinks_on: [MainBranchAudited],
    }

    fn accepts(&self, trigger: &Event) -> bool {
        remediation_target(trigger).is_some()
    }

    dry_run_via_simulation!();

    fn execute(&self, trigger: &Event) -> foundry_sdk::task_block::BlockFuture<'_> {
        let TriggerContext {
            project,
            throttle,
            payload,
            trace_id,
        } = TriggerContext::from_trigger(trigger);

        // Extract CVE from the decision. accepts() already filtered non-Proceed variants.
        let RemediateDecision::Proceed { cve } = decide_remediate(trigger) else {
            // Defensive: accepts() should have prevented reaching here for SkipClean.
            return skip!("Skipped: main branch is clean");
        };

        // Resolve project agent and path from registry.
        let entry = require_project!(self, project);
        let agent = Arc::clone(&self.agent);
        let shell = Arc::clone(&self.shell);
        let provider = super::chain_agent_provider(&payload);

        tracing::info!(%cve, "remediating vulnerability");

        Box::pin(async move {
            let project_path = PathBuf::from(&entry.path);

            let prompt = format!(
                "You are remediating vulnerability {cve} in project '{project}'. \
                 Update the affected dependencies to patched versions, \
                 fix any breaking changes caused by the updates, \
                 and ensure the project builds and passes its quality gates.\n\n\
                 {rules}\n{git_rule}",
                rules = super::suppression_guard::ADVISORY_RULES,
                git_rule = super::push_guard::COMMIT_LOCALLY_RULE,
            );

            let agent_file = super::resolve_agent_file(&entry.agent);

            let label = format!("remediate {cve}");
            let session = super::invoke_coding_agent(
                &*agent,
                &project,
                super::CodingAgentSpec {
                    working_dir: project_path,
                    prompt,
                    agent_file,
                    provider,
                    env: super::push_guard::push_disabled_environment(),
                    timeout: entry.timeout(),
                    trace_id: trace_id.clone(),
                    scratch_dir: crate::scratch::allocate_in_evidence_store(trace_id.as_deref())?,
                },
                &label,
            );
            let outcome = super::run_guard::guard_remediation(&*shell, &entry, session).await;

            let success_label = format!("Remediated {cve}");
            let failure_label = format!("Remediation of {cve} failed");
            Ok(super::build_agent_remediation_result(
                &project,
                throttle,
                outcome,
                Some(cve),
                None,
                &success_label,
                &failure_label,
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, RwLock};

    use foundry_sdk::event::{Event, EventType};
    use foundry_sdk::registry::Registry;
    use foundry_sdk::task_block::TaskBlock;

    use crate::gateway::fakes::FakeAgentGateway;
    use crate::gateway::{ModelTier, ReasoningEffort};

    use super::super::test_helpers;
    use super::{RemediateDecision, RemediateVulnerability, decide_remediate};

    fn dirty_trigger(project: &str, cve: &str) -> Event {
        test_event!(EventType::MainBranchAudited, project, { "dirty": true, "cve": cve })
    }

    fn clean_trigger(project: &str) -> Event {
        test_event!(EventType::MainBranchAudited, project, { "dirty": false, "cve": "CVE-2026-9999" })
    }

    #[test]
    fn accepts_returns_false_when_clean() {
        let agent = FakeAgentGateway::success();
        let block = RemediateVulnerability::new(
            agent,
            Arc::new(RwLock::new(Registry {
                version: 2,
                projects: vec![],
            })),
        );
        let trigger = clean_trigger("any-project");

        assert!(!block.accepts(&trigger), "should not accept clean branch events");
    }

    #[test]
    fn accepts_returns_true_when_dirty() {
        let agent = FakeAgentGateway::success();
        let block = RemediateVulnerability::new(
            agent,
            Arc::new(RwLock::new(Registry {
                version: 2,
                projects: vec![],
            })),
        );
        let trigger = dirty_trigger("any-project", "CVE-2026-1234");

        assert!(block.accepts(&trigger), "should accept dirty branch events");
    }

    #[tokio::test]
    async fn fails_when_project_not_in_registry() {
        let agent = FakeAgentGateway::success();
        let block = RemediateVulnerability::new(
            agent,
            Arc::new(RwLock::new(Registry {
                version: 2,
                projects: vec![],
            })),
        );
        let trigger = dirty_trigger("unknown-project", "CVE-2026-1234");

        let result = block.execute(&trigger).await.unwrap();
        assert!(!result.success);
        assert!(
            result.events.is_empty(),
            "expected `result.events` to be empty: {:?}",
            result.events
        );
        assert!(result.summary.contains("not found in registry"));
    }

    #[tokio::test]
    async fn emits_remediation_completed_on_agent_success() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let registry = test_helpers::registry_with_entry(test_helpers::project_entry_with_agent(
            "my-project",
            dir.path().to_str().unwrap(),
            "claude",
        ));
        let agent = FakeAgentGateway::success_with("Fixed dependency");
        let block = RemediateVulnerability::new(agent, registry);
        let trigger = dirty_trigger("my-project", "CVE-2026-9999");

        let result = block.execute(&trigger).await.unwrap();

        assert!(result.success);
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].event_type, EventType::RemediationCompleted);
        assert_eq!(result.events[0].payload["cve"], "CVE-2026-9999");
        assert_eq!(result.events[0].payload["success"], true);
    }

    #[tokio::test]
    async fn emits_remediation_completed_on_agent_failure() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let registry = test_helpers::registry_with_entry(test_helpers::project_entry_with_agent(
            "my-project",
            dir.path().to_str().unwrap(),
            "claude",
        ));
        let agent = FakeAgentGateway::failure("agent exited with code 1");
        let block = RemediateVulnerability::new(agent, registry);
        let trigger = dirty_trigger("my-project", "CVE-2026-1234");

        let result = block.execute(&trigger).await.unwrap();

        // Block still emits the event even on failure (with success=false).
        assert!(!result.success);
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].event_type, EventType::RemediationCompleted);
        assert_eq!(result.events[0].payload["success"], false);
        assert!(result.summary.contains("failed"));
    }

    #[tokio::test]
    async fn records_agent_invocation() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let registry = test_helpers::registry_with_entry(test_helpers::project_entry_with_agent(
            "my-project",
            dir.path().to_str().unwrap(),
            "claude",
        ));
        let agent = FakeAgentGateway::success();
        let block = RemediateVulnerability::new(agent.clone(), registry);
        let trigger = dirty_trigger("my-project", "CVE-2026-0001");

        block.execute(&trigger).await.unwrap();

        let invocations = agent.invocations();
        assert_eq!(invocations.len(), 1);
        assert!(invocations[0].prompt.contains("CVE-2026-0001"));
        assert_eq!(invocations[0].tier, ModelTier::Balanced);
        assert_eq!(invocations[0].effort, ReasoningEffort::Medium);
    }

    #[tokio::test]
    async fn the_remediation_agent_commits_locally_and_cannot_push() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let registry = test_helpers::registry_with_entry(test_helpers::project_entry_with_agent(
            "my-project",
            dir.path().to_str().unwrap(),
            "claude",
        ));
        let agent = FakeAgentGateway::success();
        let block = RemediateVulnerability::new(agent.clone(), registry);
        block.execute(&dirty_trigger("my-project", "CVE-2026-0001")).await.unwrap();

        let invocations = agent.invocations();
        assert!(invocations[0].prompt.contains("never push"));
        assert!(invocations[0].prompt.contains("Never suppress, ignore or allowlist"));
        assert!(
            invocations[0]
                .env
                .contains(&("GIT_CONFIG_KEY_0".to_string(), "remote.origin.pushurl".to_string())),
            "the session must run with origin's push URL disabled"
        );
    }

    // --- decide_remediate pure function tests ---

    #[test]
    fn decide_remediate_skips_when_clean() {
        let trigger = clean_trigger("proj");
        assert_eq!(decide_remediate(&trigger), RemediateDecision::SkipClean);
    }

    #[test]
    fn decide_remediate_proceeds_when_dirty() {
        let trigger = dirty_trigger("proj", "CVE-2026-1111");
        assert!(
            matches!(decide_remediate(&trigger), RemediateDecision::Proceed { cve } if cve == "CVE-2026-1111")
        );
    }

    #[test]
    fn decide_remediate_uses_empty_string_cve_when_field_absent() {
        // MainBranchAuditedPayload has `#[serde(default)] pub cve: String`, so when absent
        // the field defaults to an empty string rather than "unknown".
        let trigger = test_event!(EventType::MainBranchAudited, "proj", { "dirty": true });
        assert!(
            matches!(decide_remediate(&trigger), RemediateDecision::Proceed { cve } if cve.is_empty())
        );
    }

    #[test]
    fn dry_run_returns_empty_when_clean() {
        let agent = FakeAgentGateway::success();
        let block = RemediateVulnerability::new(
            agent,
            Arc::new(RwLock::new(Registry {
                version: 2,
                projects: vec![],
            })),
        );
        let trigger = clean_trigger("proj");
        assert!(
            block.dry_run_events(&trigger).is_empty(),
            "expected `block.dry_run_events(&trigger)` to be empty: {:?}",
            block.dry_run_events(&trigger)
        );
    }

    #[test]
    fn dry_run_and_accepts_agree_on_skip_for_clean() {
        // dry_run_events and accepts() must both reject when branch is clean.
        let agent = FakeAgentGateway::success();
        let block = RemediateVulnerability::new(
            agent,
            Arc::new(RwLock::new(Registry {
                version: 2,
                projects: vec![],
            })),
        );
        let trigger = clean_trigger("proj");
        assert!(block.dry_run_events(&trigger).is_empty(), "dry_run must skip when clean");
        assert!(!block.accepts(&trigger), "accepts() must reject when clean");
    }
}
