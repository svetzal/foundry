use std::path::PathBuf;
use std::sync::Arc;

use foundry_sdk::event::{Event, EventType};
use foundry_sdk::payload::{AssessmentCompletedPayload, ChainContext, TriageCompletedPayload};
use foundry_sdk::registry::Registry;
use foundry_sdk::task_block::{BlockKind, TaskBlock};
use foundry_sdk::workflow::WorkflowType;

use crate::gateway::{AgentGateway, AgentProvider};

use super::{ReadOnlyAgentSpec, TriggerContext, fold_agent_outcome, invoke_summary_agent};

/// Severity threshold below which triage rejects assessments as not worth correcting.
/// Below-threshold rejections are a *successful* no-op outcome of triage filtering,
/// not a failure.
pub(crate) const TRIAGE_SEVERITY_THRESHOLD: u64 = 4;

agent_block_new!(
    /// Filters assessments: rejects low-severity issues and busy-work.
    ///
    /// An assessment that names an adopted `intent` is accepted without asking
    /// an agent: the project decided to keep that intent, and a check found that
    /// its code does not.
    ///
    /// Observer — sinks on `AssessmentCompleted`.
    /// Uses `AgentGateway` with `Quick` capability and `ReadOnly` access.
    /// Emits `TriageCompleted` with `accepted: true/false` and a reason.
    pub struct TriageAssessment
);

impl TaskBlock for TriageAssessment {
    task_block_meta! {
        name: "Triage Assessment",
        kind: Observer,
        sinks_on: [AssessmentCompleted],
    }

    fn execute(&self, trigger: &Event) -> foundry_sdk::task_block::BlockFuture<'_> {
        let TriggerContext {
            project,
            throttle,
            payload,
            trace_id,
        } = TriggerContext::from_trigger(trigger);

        let entry = require_project!(self, project);
        let agent = Arc::clone(&self.agent);

        let assessment_payload = parse_payload!(trigger, AssessmentCompletedPayload);

        Box::pin(async move {
            let project_path = PathBuf::from(&entry.path);

            let severity = i64::try_from(assessment_payload.severity).unwrap_or(5);
            let principle = assessment_payload.principle.clone();
            let category = assessment_payload.category.clone();
            let assessment = assessment_payload.assessment.clone();

            let intent = assessment_payload.intent.clone();

            let (accepted, reason) = if let Some(key) = &intent {
                (true, format!("the project adopted `{key}`, and a check found it not held"))
            } else {
                let agent_file = super::resolve_agent_file(&entry.agent);
                let prompt = build_triage_prompt(
                    &project,
                    severity,
                    &principle,
                    &category,
                    &assessment,
                    TRIAGE_SEVERITY_THRESHOLD,
                );

                let provider = super::chain_agent_provider(&payload);
                run_triage_agent(
                    &*agent,
                    project_path,
                    agent_file,
                    prompt,
                    provider,
                    &project,
                    trace_id.clone(),
                )
                .await
            };

            tracing::info!(
                project = %project,
                accepted = accepted,
                reason = %reason,
                "triage completed"
            );

            let chain = ChainContext::extract_from(&payload);
            super::emit_result(
                if accepted {
                    format!("{project}: triage accepted — {reason}")
                } else {
                    format!("{project}: triage rejected — {reason}")
                },
                EventType::TriageCompleted,
                &project,
                throttle,
                &TriageCompletedPayload {
                    project: project.clone(),
                    accepted,
                    reason: reason.clone(),
                    // SAFETY: severity.max(0) is guaranteed non-negative; cast is lossless.
                    #[allow(clippy::cast_sign_loss)]
                    severity: severity.max(0) as u64,
                    principle: principle.clone(),
                    category: category.clone(),
                    assessment: assessment.clone(),
                    workflow: WorkflowType::Iterate.to_string(),
                    intent,
                    chain,
                },
            )
        })
    }
}

fn build_triage_prompt(
    project: &str,
    severity: i64,
    principle: &str,
    category: &str,
    assessment: &str,
    threshold: u64,
) -> String {
    super::json_output_prompt(
        &format!(
            "You are triaging an assessment for project '{project}'.\n\n\
             Assessment:\n\
             - Severity: {severity}/10\n\
             - Principle: {principle}\n\
             - Category: {category}\n\
             - Details: {assessment}\n\n\
             Decide whether this assessment should be accepted for correction.\n\
             Accept if: severity >= {threshold} AND the work is substantive (not busy-work like \
             trivial comment changes, whitespace formatting, or purely cosmetic tweaks).\n\
             Reject if: severity < {threshold} OR the work is busy-work."
        ),
        "{{\"accepted\": true/false, \"reason\": \"<brief explanation>\"}}",
    )
}

async fn run_triage_agent(
    agent: &dyn AgentGateway,
    project_path: PathBuf,
    agent_file: Option<std::path::PathBuf>,
    prompt: String,
    provider: Option<AgentProvider>,
    project: &str,
    trace_id: Option<String>,
) -> (bool, String) {
    let outcome = invoke_summary_agent(
        agent,
        project,
        ReadOnlyAgentSpec {
            prompt,
            working_dir: project_path,
            agent_file,
            provider,
            timeout: std::time::Duration::from_secs(120),
            trace_id: trace_id.clone(),
            requires_json: true,
        },
        "triage assessment",
    )
    .await;

    fold_agent_outcome(
        outcome,
        project,
        "triage assessment",
        |stdout| parse_triage(&stdout),
        |ns| {
            if ns.unavailable {
                (true, format!("agent unavailable: {}, defaulting to accept", ns.error))
            } else {
                // Default to accepting on agent failure — better to attempt the fix
                (true, "triage agent failed, defaulting to accept".to_string())
            }
        },
    )
}

/// Parse the JSON triage output from the agent.
fn parse_triage(output: &str) -> (bool, String) {
    if let Some(json) = super::parse_agent_json(output) {
        let accepted = json.get("accepted").and_then(serde_json::Value::as_bool).unwrap_or(true);
        let reason = json
            .get("reason")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("no reason given")
            .to_string();
        (accepted, reason)
    } else {
        // Default to accept if we can't parse
        (true, "could not parse triage response, defaulting to accept".to_string())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, RwLock};

    use crate::gateway::fakes::FakeAgentGateway;
    use foundry_sdk::event::EventType;
    use foundry_sdk::registry::Registry;
    use foundry_sdk::task_block::TaskBlock;

    use super::super::test_helpers;
    use super::{TriageAssessment, build_triage_prompt, parse_triage};

    assert_block_meta!(
        TriageAssessment::new(
            FakeAgentGateway::success(),
            Arc::new(RwLock::new(Registry { version: 2, projects: vec![] })),
        ),
        kind: Observer,
        sinks_on: [AssessmentCompleted],
    );

    #[tokio::test]
    async fn accepts_high_severity_assessment() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let agent = FakeAgentGateway::success_with(
            r#"{"accepted": true, "reason": "severity warrants fix"}"#,
        );
        let registry =
            test_helpers::registry_with_project("my-project", dir.path().to_str().unwrap());
        let block = TriageAssessment::new(agent.clone(), registry);
        let trigger = test_event!(EventType::AssessmentCompleted, "my-project", {
            "project": "my-project",
            "severity": 7,
            "principle": "DRY",
            "category": "duplication",
            "assessment": "Several methods duplicate validation logic.",
            "audit_name": "fix-duplication",
            "workflow": "iterate",
        });

        let result = block.execute(&trigger).await.unwrap();

        assert!(result.success);
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].event_type, EventType::TriageCompleted);
        assert_eq!(result.events[0].payload["accepted"], true);

        let invocations = agent.invocations();
        assert!(
            invocations[0].requires_json,
            "a block that parses a typed JSON answer must license the gateway's one-shot recovery"
        );
    }

    #[tokio::test]
    async fn rejects_low_severity_assessment() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let agent = FakeAgentGateway::success_with(
            r#"{"accepted": false, "reason": "too trivial to fix"}"#,
        );
        let registry =
            test_helpers::registry_with_project("my-project", dir.path().to_str().unwrap());
        let block = TriageAssessment::new(agent, registry);
        let trigger = test_event!(EventType::AssessmentCompleted, "my-project", {
            "project": "my-project",
            "severity": 7,
            "principle": "DRY",
            "category": "duplication",
            "assessment": "Several methods duplicate validation logic.",
            "audit_name": "fix-duplication",
            "workflow": "iterate",
        });

        let result = block.execute(&trigger).await.unwrap();

        assert!(result.success);
        assert_eq!(result.events[0].payload["accepted"], false);
        assert!(result.events[0].payload["reason"].as_str().unwrap().contains("trivial"));
    }

    #[tokio::test]
    async fn accepts_an_adopted_intent_that_is_not_held_without_asking_an_agent() {
        let agent = FakeAgentGateway::success_with(r#"{"accepted": false, "reason": "trivial"}"#);
        let registry = test_helpers::registry_with_project("my-project", "/tmp/test");
        let block = TriageAssessment::new(agent.clone(), registry);
        let trigger = test_event!(EventType::AssessmentCompleted, "my-project", {
            "project": "my-project",
            "severity": 1,
            "principle": "Centralize lints",
            "category": "conventions",
            "assessment": "Lints are scattered.",
            "workflow": "iterate",
            "intent": "b/lints",
        });

        let result = block.execute(&trigger).await.unwrap();

        assert_eq!(result.events[0].payload["accepted"], true);
        assert_eq!(result.events[0].payload["intent"], "b/lints");
        assert!(result.events[0].payload["reason"].as_str().unwrap().contains("b/lints"));
        assert!(agent.invocations().is_empty());
    }

    #[tokio::test]
    async fn forwards_assessment_fields() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let agent = FakeAgentGateway::success_with(r#"{"accepted": true, "reason": "ok"}"#);
        let registry =
            test_helpers::registry_with_project("my-project", dir.path().to_str().unwrap());
        let block = TriageAssessment::new(agent, registry);
        let trigger = test_event!(EventType::AssessmentCompleted, "my-project", {
            "project": "my-project",
            "severity": 7,
            "principle": "DRY",
            "category": "duplication",
            "assessment": "Several methods duplicate validation logic.",
            "audit_name": "fix-duplication",
            "workflow": "iterate",
        });

        let result = block.execute(&trigger).await.unwrap();

        assert_eq!(result.events[0].payload["severity"], 7);
        assert_eq!(result.events[0].payload["principle"], "DRY");
        assert_eq!(result.events[0].payload["audit_name"], "fix-duplication");
        assert!(result.events[0].payload.get("intent").is_none());
    }

    #[test]
    fn build_triage_prompt_contains_threshold_and_severity() {
        let prompt =
            build_triage_prompt("my-project", 7, "DRY", "duplication", "Duplicate logic.", 4);
        assert!(prompt.contains("my-project"), "expected project name");
        assert!(prompt.contains("7/10"), "expected severity value");
        assert!(prompt.contains("DRY"), "expected principle");
        assert!(prompt.contains("duplication"), "expected category");
        assert!(prompt.contains("Duplicate logic"), "expected assessment");
        assert!(prompt.contains('4'.to_string().as_str()), "expected threshold value");
    }

    #[test]
    fn parse_triage_extracts_json() {
        let output = r#"{"accepted": false, "reason": "busy-work"}"#;
        let (accepted, reason) = parse_triage(output);
        assert!(!accepted);
        assert_eq!(reason, "busy-work");
    }

    #[test]
    fn parse_triage_defaults_to_accept_on_invalid() {
        let (accepted, _) = parse_triage("not json");
        assert!(accepted);
    }
}
