use foundry_sdk::files::FileProbe as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use foundry_sdk::event::{Event, EventType};
use foundry_sdk::payload::PipelineCheckedPayload;
use foundry_sdk::registry::Registry;
use foundry_sdk::task_block::{BlockKind, TaskBlock, TaskBlockResult};

use crate::gateway::{AgentGateway, AgentProvider, ProcessShellGateway, ShellGateway};

use super::{SimulatedSuccess, TriggerContext};

/// Decision outcome for a remediate-pipeline trigger.
///
/// Centralises the `passing` guard shared between `dry_run_events` and `execute`.
#[derive(Debug, PartialEq)]
enum PipelineRemediateDecision {
    /// Pipeline is passing — nothing to remediate.
    SkipPassing,
    /// Pipeline is failing — proceed with remediation.
    Proceed,
    /// Trigger payload could not be parsed.
    InvalidPayload,
}

/// Evaluate the trigger and decide what `RemediatePipeline` should do.
fn decide_pipeline_remediate(trigger: &Event) -> PipelineRemediateDecision {
    match trigger.parse_payload::<PipelineCheckedPayload>() {
        Ok(p) if p.passing => PipelineRemediateDecision::SkipPassing,
        Ok(_) => PipelineRemediateDecision::Proceed,
        Err(_) => PipelineRemediateDecision::InvalidPayload,
    }
}

/// Whether `RemediatePipeline` will run on `trigger`.
///
/// This is the block's `accepts()` predicate, named so the work-item ledger
/// records a remediation item exactly when a pipeline remediation runs, rather
/// than re-deriving the `passing` guard beside it.
pub(super) fn pipeline_remediation_will_proceed(trigger: &Event) -> bool {
    matches!(decide_pipeline_remediate(trigger), PipelineRemediateDecision::Proceed)
}

agent_execution_block! {
    /// Attempts to fix a failing GitHub Actions pipeline.
    /// Mutator -- simulated success at `dry_run`.
    ///
    /// Self-filters: only acts when `passing=false` in the trigger payload.
    ///
    /// Uses `AgentGateway` with `Coding` capability and `Full` access to
    /// diagnose and fix the CI failure. The session runs with pushing
    /// disabled and between `run_guard`'s checks: a fix that silences an
    /// audit job by suppressing an advisory, or an agent that pushes, fails
    /// the remediation with `needs_review` and nothing is pushed.
    pub struct RemediatePipeline
}

impl RemediatePipeline {
    /// Generous timeout for Claude CLI -- pipeline fixes can take several minutes.
    const CLAUDE_TIMEOUT: Duration = Duration::from_secs(900); // 15 minutes
}

impl SimulatedSuccess for RemediatePipeline {
    type Outcome = Option<()>;

    fn simulate(&self, trigger: &Event) -> Option<()> {
        match decide_pipeline_remediate(trigger) {
            PipelineRemediateDecision::InvalidPayload => {
                tracing::warn!(
                    "simulate: invalid PipelineChecked payload; will emit no dry-run events"
                );
                None
            }
            PipelineRemediateDecision::SkipPassing => None,
            PipelineRemediateDecision::Proceed => Some(()),
        }
    }

    fn success_events(&self, trigger: &Event, outcome: &Option<()>) -> Vec<Event> {
        match outcome {
            None => vec![],
            Some(()) => super::dry_run_remediation_event(trigger, None, Some(true)),
        }
    }
}

impl TaskBlock for RemediatePipeline {
    task_block_meta! {
        name: "Remediate Pipeline",
        kind: Mutator,
        sinks_on: [PipelineChecked],
    }

    fn accepts(&self, trigger: &Event) -> bool {
        pipeline_remediation_will_proceed(trigger)
    }

    dry_run_via_simulation!();

    fn execute(&self, trigger: &Event) -> foundry_sdk::task_block::BlockFuture<'_> {
        let TriggerContext {
            project,
            throttle,
            payload,
            trace_id,
        } = TriggerContext::from_trigger(trigger);

        // SkipPassing is handled by accepts(); InvalidPayload is an error condition.
        if let PipelineRemediateDecision::InvalidPayload = decide_pipeline_remediate(trigger) {
            let err = anyhow::anyhow!("invalid PipelineChecked payload");
            return Box::pin(async move { Err(err) });
        }

        // Now we know the pipeline is failing; get typed fields.
        let p = parse_payload!(trigger, PipelineCheckedPayload);
        let failure_logs = p.failure_logs.unwrap_or_default();
        let run_name = p.run_name.clone().unwrap_or_default();
        let provider = super::chain_agent_provider(&payload);

        let entry = require_project!(self, project);
        let agent = Arc::clone(&self.agent);
        let shell = Arc::clone(&self.shell);

        tracing::info!(%project, %run_name, "remediating pipeline failure");

        Box::pin(run_remediation(
            RemediationRequest {
                project,
                throttle,
                run_name,
                failure_logs,
                entry,
                provider,
                trace_id,
            },
            agent,
            shell,
        ))
    }
}

struct RemediationRequest {
    project: String,
    throttle: foundry_sdk::throttle::Throttle,
    run_name: String,
    failure_logs: String,
    entry: foundry_sdk::registry::ProjectEntry,
    provider: Option<AgentProvider>,
    trace_id: Option<String>,
}

async fn run_remediation(
    request: RemediationRequest,
    agent: Arc<dyn AgentGateway>,
    shell: Arc<dyn ShellGateway>,
) -> anyhow::Result<TaskBlockResult> {
    let RemediationRequest {
        project,
        throttle,
        run_name,
        failure_logs,
        entry,
        provider,
        trace_id,
    } = request;
    let project_path = PathBuf::from(&entry.path);

    // Verify AGENTS.md exists -- required by Claude Code for agentic automation.
    let agents_md = project_path.join("AGENTS.md");
    if !agents_md.present() {
        tracing::warn!(path = %agents_md.display(), "AGENTS.md not found, skipping pipeline remediation");
        return Ok(TaskBlockResult::failure(format!(
            "AGENTS.md not found at {}; cannot invoke Claude CLI",
            agents_md.display()
        )));
    }

    let prompt = format!(
        "The GitHub Actions CI pipeline '{run_name}' for project '{project}' is failing. \
         Diagnose and fix the CI failure so the pipeline passes.\n\n\
         {git_rule}\n\
         Failure logs:\n{failure_logs}",
        git_rule = super::push_guard::COMMIT_LOCALLY_RULE,
    );

    let agent_file = super::resolve_agent_file(&entry.agent);

    let session = super::invoke_coding_agent(
        &*agent,
        &project,
        super::CodingAgentSpec {
            working_dir: project_path,
            prompt,
            agent_file,
            provider,
            env: super::push_guard::push_disabled_environment(),
            timeout: RemediatePipeline::CLAUDE_TIMEOUT,
            trace_id: trace_id.clone(),
            scratch_dir: crate::scratch::allocate_in_evidence_store(trace_id.as_deref())?,
        },
        "remediate pipeline",
    );
    let outcome = super::run_guard::guard_remediation(&*shell, &entry, session).await;

    Ok(super::build_agent_remediation_result(
        &project,
        throttle,
        outcome,
        None,
        Some(true),
        "Pipeline fixed",
        "Pipeline fix failed",
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, RwLock};

    use foundry_sdk::event::EventType;
    use foundry_sdk::registry::Registry;
    use foundry_sdk::task_block::TaskBlock;

    use crate::gateway::fakes::FakeAgentGateway;

    use super::super::test_helpers;
    use super::{PipelineRemediateDecision, RemediatePipeline, decide_pipeline_remediate};

    assert_block_meta!(
        RemediatePipeline::new(FakeAgentGateway::success(), Arc::new(RwLock::new(Registry { version: 2, projects: vec![] }))),
        kind: Mutator,
        sinks_on: [PipelineChecked],
    );

    #[test]
    fn accepts_returns_false_when_passing() {
        let agent = FakeAgentGateway::success();
        let block = RemediatePipeline::new(agent, test_helpers::empty_registry());
        let t = test_event!(EventType::PipelineChecked, "my-project", {
            "passing": true,
            "conclusion": "success",
            "run_id": 12345,
            "run_name": "CI",
        });

        assert!(!block.accepts(&t), "should not accept passing pipeline events");
    }

    #[test]
    fn accepts_returns_true_when_failing() {
        let agent = FakeAgentGateway::success();
        let block = RemediatePipeline::new(agent, test_helpers::empty_registry());
        let t = test_event!(EventType::PipelineChecked, "my-project", {
            "passing": false,
            "conclusion": "failure",
            "run_id": 12345,
            "run_name": "CI",
        });

        assert!(block.accepts(&t), "should accept failing pipeline events");
    }

    #[test]
    fn accepts_returns_false_for_invalid_payload() {
        let agent = FakeAgentGateway::success();
        let block = RemediatePipeline::new(agent, test_helpers::empty_registry());
        let t = foundry_sdk::event::Event::new(
            foundry_sdk::event::EventType::PipelineChecked,
            "proj".to_string(),
            foundry_sdk::throttle::Throttle::Full,
            serde_json::json!("not an object"),
        );

        assert!(!block.accepts(&t), "should not accept events with invalid payload");
    }

    #[tokio::test]
    async fn fails_when_project_not_in_registry() {
        let agent = FakeAgentGateway::success();
        let block = RemediatePipeline::new(agent, test_helpers::empty_registry());
        let t = test_event!(EventType::PipelineChecked, "unknown-project", {
            "passing": false,
            "conclusion": "failure",
            "run_id": 99999,
            "run_name": "CI",
            "failure_logs": "error: test failed",
        });

        let result = block.execute(&t).await.unwrap();
        assert!(!result.success);
        assert!(
            result.events.is_empty(),
            "expected `result.events` to be empty: {:?}",
            result.events
        );
        assert!(result.summary.contains("not found in registry"));
    }

    #[tokio::test]
    async fn successful_remediation_emits_remediation_completed() {
        let (mut entry, _dir) = test_helpers::project_entry_with_agents_md("my-project", true);
        entry.repo = "owner/repo".to_string();
        let registry = test_helpers::registry_with_entry(entry);
        let agent = FakeAgentGateway::success_with("Fixed the CI pipeline");
        let block = RemediatePipeline::new(agent, registry);
        let t = test_event!(EventType::PipelineChecked, "my-project", {
            "passing": false,
            "conclusion": "failure",
            "run_id": 99999,
            "run_name": "CI",
            "failure_logs": "error: test failed",
        });

        let result = block.execute(&t).await.unwrap();

        assert!(result.success);
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].event_type, EventType::RemediationCompleted);
        assert_eq!(result.events[0].payload["pipeline_fix"], true);
        assert_eq!(result.events[0].payload["success"], true);
    }

    #[tokio::test]
    async fn the_pipeline_agent_commits_locally_and_cannot_push() {
        let (mut entry, _dir) = test_helpers::project_entry_with_agents_md("my-project", true);
        entry.repo = "owner/repo".to_string();
        let registry = test_helpers::registry_with_entry(entry);
        let agent = FakeAgentGateway::success();
        let block = RemediatePipeline::new(agent.clone(), registry);
        let t = test_event!(EventType::PipelineChecked, "my-project", {
            "passing": false,
            "conclusion": "failure",
            "run_id": 99999,
            "run_name": "CI",
            "failure_logs": "error: test failed",
        });
        block.execute(&t).await.unwrap();

        let invocations = agent.invocations();
        assert!(invocations[0].prompt.contains("never push"));
        assert!(
            invocations[0]
                .env
                .contains(&("GIT_CONFIG_KEY_0".to_string(), "remote.origin.pushurl".to_string()))
        );
    }

    #[tokio::test]
    async fn failed_remediation_still_emits_event() {
        let (mut entry, _dir) = test_helpers::project_entry_with_agents_md("my-project", true);
        entry.repo = "owner/repo".to_string();
        let registry = test_helpers::registry_with_entry(entry);
        let agent = FakeAgentGateway::failure("agent exited with code 1");
        let block = RemediatePipeline::new(agent, registry);
        let t = test_event!(EventType::PipelineChecked, "my-project", {
            "passing": false,
            "conclusion": "failure",
            "run_id": 99999,
            "run_name": "CI",
            "failure_logs": "error: test failed",
        });

        let result = block.execute(&t).await.unwrap();

        assert!(!result.success);
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].event_type, EventType::RemediationCompleted);
        assert_eq!(result.events[0].payload["success"], false);
        assert!(result.summary.contains("failed"));
    }

    #[tokio::test]
    async fn a_pipeline_fix_that_ignores_an_advisory_needs_review() {
        use crate::gateway::fakes::{FakeShellGateway, printed};
        use foundry_sdk::files::FileProbe as _;

        let (entry, _dir) = test_helpers::project_entry_with_agents_md("my-project", true);
        let registry = test_helpers::registry_with_entry(entry);
        // The audit job fails; the agent silences it instead of upgrading.
        let agent = Arc::new(test_helpers::ActingAgent {
            act: |dir: &std::path::Path| {
                foundry_sdk::files::write(
                    dir.join("deny.toml"),
                    "[advisories]\nignore = [\"RUSTSEC-2026-0001\"]\n",
                )
                .unwrap();
            },
        });
        // Nothing is committed or pushed; the new file is the agent's change.
        let git = FakeShellGateway::answering(|call| {
            let dir = std::path::Path::new(&call.working_dir);
            Ok(match call.args().as_slice() {
                ["rev-parse", ..] | ["merge-base", "start", "start"] => printed("start\n"),
                ["fetch", "-q", "origin", "main"]
                | ["merge-base", "--is-ancestor", "start", "HEAD"]
                | ["diff", "-U0", "--no-color", "start"] => printed(""),
                ["ls-files", "--others", "--exclude-standard", "-z"] => {
                    printed(if dir.join("deny.toml").present() {
                        "deny.toml\0"
                    } else {
                        ""
                    })
                }
                other => panic!("unexpected git {other:?}"),
            })
        });
        let block = RemediatePipeline::with_gateways(agent, registry, git);
        let t = test_event!(EventType::PipelineChecked, "my-project", {
            "passing": false,
            "conclusion": "failure",
            "run_id": 1,
            "run_name": "CI",
            "failure_logs": "error[vulnerability]: RUSTSEC-2026-0001",
        });

        let result = block.execute(&t).await.unwrap();

        assert!(!result.success, "{}", result.summary);
        let payload = &result.events[0].payload;
        assert_eq!(payload["success"], false);
        let reason = payload["needs_review"].as_str().expect("needs_review");
        assert!(reason.contains("RUSTSEC-2026-0001"), "{reason}");
    }

    // --- decide_pipeline_remediate pure function tests ---

    #[test]
    fn decide_pipeline_remediate_skips_when_passing() {
        let t = test_event!(EventType::PipelineChecked, "proj", {
            "passing": true,
            "conclusion": "success",
            "run_id": 1,
            "run_name": "CI",
        });
        assert_eq!(decide_pipeline_remediate(&t), PipelineRemediateDecision::SkipPassing);
    }

    #[test]
    fn decide_pipeline_remediate_proceeds_when_failing() {
        let t = test_event!(EventType::PipelineChecked, "proj", {
            "passing": false,
            "conclusion": "failure",
            "run_id": 2,
            "run_name": "CI",
        });
        assert_eq!(decide_pipeline_remediate(&t), PipelineRemediateDecision::Proceed);
    }

    #[test]
    fn decide_pipeline_remediate_invalid_for_non_object_payload() {
        let t = foundry_sdk::event::Event::new(
            foundry_sdk::event::EventType::PipelineChecked,
            "proj".to_string(),
            foundry_sdk::throttle::Throttle::Full,
            serde_json::json!("not an object"),
        );
        assert_eq!(decide_pipeline_remediate(&t), PipelineRemediateDecision::InvalidPayload);
    }

    #[test]
    fn dry_run_returns_empty_when_passing() {
        let block =
            RemediatePipeline::new(FakeAgentGateway::success(), test_helpers::empty_registry());
        let t = test_event!(EventType::PipelineChecked, "proj", {
            "passing": true,
            "conclusion": "success",
            "run_id": 1,
            "run_name": "CI",
        });
        assert!(
            block.dry_run_events(&t).is_empty(),
            "expected `block.dry_run_events(&t)` to be empty: {:?}",
            block.dry_run_events(&t)
        );
    }

    #[test]
    fn dry_run_and_accepts_agree_on_skip_for_passing() {
        // dry_run_events and accepts() must both reject when pipeline is passing.
        let block =
            RemediatePipeline::new(FakeAgentGateway::success(), test_helpers::empty_registry());
        let t = test_event!(EventType::PipelineChecked, "proj", {
            "passing": true,
            "conclusion": "success",
            "run_id": 1,
            "run_name": "CI",
        });
        assert!(block.dry_run_events(&t).is_empty(), "dry_run must skip passing pipeline");
        assert!(!block.accepts(&t), "accepts() must reject passing pipeline events");
    }
}
