use std::path::PathBuf;
use std::sync::Arc;

use foundry_sdk::event::{Event, EventType};
use foundry_sdk::payload::{AssessmentCompletedPayload, ChainContext, PreflightCompletedPayload};
use foundry_sdk::registry::Registry;
use foundry_sdk::task_block::{BlockKind, TaskBlock, TaskBlockResult};
use foundry_sdk::workflow::WorkflowType;

use crate::gateway::{AgentGateway, AgentProvider};

use super::{
    ReadOnlyAgentSpec, TriggerContext, fold_agent_outcome, invoke_reasoning_agent,
    invoke_summary_agent,
};

agent_block_new!(
    /// Identifies the most-violated engineering principle in the project.
    ///
    /// Observer — sinks on `PreflightCompleted` (filters for iterate workflow + passed only).
    /// Uses `AgentGateway` with `Reasoning` capability and `ReadOnly` access for the
    /// assessment, then `Quick` capability for generating a kebab-case audit filename.
    /// Emits `AssessmentCompleted` with severity, principle, category, prose, and audit name.
    pub struct AssessProject
);

fn accepts_assess_project(trigger: &Event) -> bool {
    let Ok(p) = trigger.parse_payload::<PreflightCompletedPayload>() else {
        return false;
    };
    let workflow = WorkflowType::from_payload(&trigger.payload);
    workflow == WorkflowType::Iterate && p.all_passed
}

impl TaskBlock for AssessProject {
    task_block_meta! {
        name: "Assess Project",
        kind: Observer,
        sinks_on: [PreflightCompleted],
    }

    fn accepts(&self, trigger: &Event) -> bool {
        accepts_assess_project(trigger)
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

        let provider = super::chain_agent_provider(&payload);

        Box::pin(async move {
            let project_path = PathBuf::from(&entry.path);
            let agent_file = super::resolve_agent_file(&entry.agent);

            let (severity, principle, category, assessment) = match run_assessment_agent(
                &agent,
                &project,
                project_path.clone(),
                agent_file.clone(),
                provider,
                entry.timeout(),
                trace_id.clone(),
            )
            .await
            {
                Ok(v) => v,
                Err(err) => {
                    return Ok(TaskBlockResult::failure(format!("agent unavailable: {err}")));
                }
            };

            let audit_name = run_naming_agent(
                &agent,
                &project,
                NamingAgentArgs {
                    principle: principle.clone(),
                    category: category.clone(),
                    project_path,
                    agent_file,
                    provider,
                    trace_id: trace_id.clone(),
                },
            )
            .await;

            tracing::info!(
                project = %project,
                severity = severity,
                principle = %principle,
                category = %category,
                audit_name = %audit_name,
                "assessment completed"
            );

            let chain = ChainContext::extract_from(&payload);
            super::emit_result(
                format!("{project}: assessed — severity {severity}, {principle}"),
                EventType::AssessmentCompleted,
                &project,
                throttle,
                &AssessmentCompletedPayload {
                    project: project.clone(),
                    // SAFETY: severity.max(0) is guaranteed non-negative; cast is lossless.
                    #[allow(clippy::cast_sign_loss)]
                    severity: severity.max(0) as u64,
                    principle: principle.clone(),
                    category: category.clone(),
                    assessment: assessment.clone(),
                    audit_name: Some(audit_name.clone()),
                    workflow: WorkflowType::Iterate.to_string(),
                    chain,
                },
            )
        })
    }
}

async fn run_assessment_agent(
    agent: &Arc<dyn AgentGateway>,
    project: &str,
    project_path: PathBuf,
    agent_file: Option<PathBuf>,
    provider: Option<AgentProvider>,
    timeout: std::time::Duration,
    trace_id: Option<String>,
) -> anyhow::Result<(i64, String, String, String)> {
    let assess_prompt = super::json_output_prompt(
        &format!(
            "You are assessing the project '{project}' for code quality improvements.\n\n\
             Analyze the codebase and identify the single most-violated engineering principle. \
             Consider: code clarity, test coverage, error handling, naming, duplication, \
             separation of concerns, and adherence to the project's stated conventions."
        ),
        "{{\n  \
           \"severity\": <1-10 integer>,\n  \
           \"principle\": \"<the principle being violated>\",\n  \
           \"category\": \"<one of: clarity, testing, error-handling, naming, duplication, architecture, conventions>\",\n  \
           \"assessment\": \"<2-3 sentence description of the violation and where it occurs>\"\n\
         }}",
    );

    let outcome = invoke_reasoning_agent(
        agent.as_ref(),
        project,
        ReadOnlyAgentSpec {
            prompt: assess_prompt,
            working_dir: project_path,
            agent_file,
            provider,
            timeout,
            trace_id,
            requires_json: true,
        },
        "assess project",
    )
    .await;

    fold_agent_outcome(
        outcome,
        project,
        "assess project",
        |stdout| Ok(parse_assessment(&stdout)),
        |ns| {
            if ns.unavailable {
                Err(anyhow::anyhow!(ns.error))
            } else {
                Ok((5, "unknown".to_string(), "conventions".to_string(), ns.error))
            }
        },
    )
}

struct NamingAgentArgs {
    principle: String,
    category: String,
    project_path: PathBuf,
    agent_file: Option<PathBuf>,
    provider: Option<AgentProvider>,
    trace_id: Option<String>,
}

async fn run_naming_agent(
    agent: &Arc<dyn AgentGateway>,
    project: &str,
    args: NamingAgentArgs,
) -> String {
    let NamingAgentArgs {
        principle,
        category,
        project_path,
        agent_file,
        provider,
        trace_id,
    } = args;
    let name_prompt = format!(
        "Generate a short kebab-case filename (no extension) that describes this assessment: \
         principle={principle}, category={category}. \
         Output ONLY the kebab-case string, nothing else. Example: fix-error-handling"
    );

    let outcome = invoke_summary_agent(
        agent.as_ref(),
        project,
        ReadOnlyAgentSpec {
            prompt: name_prompt,
            working_dir: project_path,
            agent_file,
            provider,
            timeout: std::time::Duration::from_secs(60),
            trace_id: trace_id.clone(),
            // The naming agent answers with a bare kebab-case string, not JSON.
            requires_json: false,
        },
        "name assessment",
    )
    .await;

    fold_agent_outcome(
        outcome,
        project,
        "name assessment",
        |stdout| {
            let name = stdout.trim().to_string();
            if name.is_empty() {
                format!("assess-{category}")
            } else {
                name
            }
        },
        |_ns| format!("assess-{category}"),
    )
}

/// Parse the JSON assessment output from the agent.
fn parse_assessment(output: &str) -> (i64, String, String, String) {
    if let Some(json) = super::parse_agent_json(output) {
        let severity = json.get("severity").and_then(serde_json::Value::as_i64).unwrap_or(5);
        let principle = json
            .get("principle")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let category = json
            .get("category")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("conventions")
            .to_string();
        let assessment = json
            .get("assessment")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        (severity, principle, category, assessment)
    } else {
        // Fallback: use first line as assessment
        let first_line = output.lines().next().unwrap_or("assessment failed");
        (5, "unknown".to_string(), "conventions".to_string(), first_line.to_string())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, RwLock};

    use foundry_sdk::event::{Event, EventType};
    use foundry_sdk::registry::Registry;
    use foundry_sdk::task_block::TaskBlock;
    use foundry_sdk::throttle::Throttle;

    use crate::gateway::fakes::FakeAgentGateway;
    use crate::gateway::{AgentAccess, ModelTier, ReasoningEffort};

    use super::super::test_helpers;
    use super::{AssessProject, parse_assessment};

    assert_block_meta!(
        AssessProject::new(
            FakeAgentGateway::success(),
            Arc::new(RwLock::new(Registry { version: 2, projects: vec![] })),
        ),
        kind: Observer,
        sinks_on: [PreflightCompleted],
    );

    #[test]
    fn accepts_returns_false_for_non_iterate_workflow() {
        let agent = FakeAgentGateway::success();
        let registry = test_helpers::registry_with_project("my-project", "/tmp/test");
        let block = AssessProject::new(agent, registry);
        let trigger = Event::new(
            EventType::PreflightCompleted,
            "my-project".to_string(),
            Throttle::Full,
            serde_json::json!({
                "project": "my-project",
                "workflow": "maintain",
                "all_passed": true,
                "required_passed": true,
                "results": [],
            }),
        );

        assert!(!block.accepts(&trigger), "should not accept non-iterate workflow");
    }

    #[test]
    fn accepts_returns_false_for_failed_preflight() {
        let agent = FakeAgentGateway::success();
        let registry = test_helpers::registry_with_project("my-project", "/tmp/test");
        let block = AssessProject::new(agent, registry);
        let trigger = Event::new(
            EventType::PreflightCompleted,
            "my-project".to_string(),
            Throttle::Full,
            serde_json::json!({
                "project": "my-project",
                "workflow": "iterate",
                "all_passed": false,
                "required_passed": false,
                "results": [],
            }),
        );

        assert!(!block.accepts(&trigger), "should not accept failed preflight");
    }

    #[test]
    fn accepts_returns_true_for_iterate_with_passed_preflight() {
        let agent = FakeAgentGateway::success();
        let registry = test_helpers::registry_with_project("my-project", "/tmp/test");
        let block = AssessProject::new(agent, registry);
        let trigger = Event::new(
            EventType::PreflightCompleted,
            "my-project".to_string(),
            Throttle::Full,
            serde_json::json!({
                "project": "my-project",
                "workflow": "iterate",
                "all_passed": true,
                "required_passed": true,
                "results": [],
            }),
        );

        assert!(block.accepts(&trigger), "should accept iterate with passed preflight");
    }

    #[tokio::test]
    async fn assesses_project_successfully() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let agent = FakeAgentGateway::sequence(vec![
            // Assessment response
            crate::gateway::AgentResponse {
                stdout: r#"{"severity": 7, "principle": "DRY", "category": "duplication", "assessment": "Several methods duplicate validation logic."}"#.to_string(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
                failure: None,
            },
            // Name generation response
            crate::gateway::AgentResponse {
                stdout: "fix-duplicate-validation".to_string(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
                failure: None,
            },
        ]);
        let registry =
            test_helpers::registry_with_project("my-project", dir.path().to_str().unwrap());
        let block = AssessProject::new(agent.clone(), registry);
        let trigger = test_event!(EventType::PreflightCompleted, "my-project", {
            "project": "my-project",
            "workflow": "iterate",
            "all_passed": true,
            "required_passed": true,
            "results": [],
        });

        let result = block.execute(&trigger).await.unwrap();

        assert!(result.success);
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].event_type, EventType::AssessmentCompleted);
        assert_eq!(result.events[0].payload["severity"], 7);
        assert_eq!(result.events[0].payload["principle"], "DRY");
        assert_eq!(result.events[0].payload["category"], "duplication");
        assert_eq!(result.events[0].payload["audit_name"], "fix-duplicate-validation");

        let invocations = agent.invocations();
        assert_eq!(invocations.len(), 2);
        assert_eq!(invocations[0].access, AgentAccess::ReadOnly);
        assert_eq!(invocations[0].tier, ModelTier::Deep);
        assert_eq!(invocations[0].effort, ReasoningEffort::High);
        assert_eq!(invocations[1].tier, ModelTier::Fast);
        assert_eq!(invocations[1].effort, ReasoningEffort::Low);
        assert!(
            invocations[0].requires_json,
            "the assessment answer is parsed as JSON, so it must license the gateway's recovery"
        );
        assert!(
            !invocations[1].requires_json,
            "the naming answer is a bare kebab-case string, not JSON"
        );
    }

    #[test]
    fn parse_assessment_extracts_json() {
        let output = r#"{"severity": 8, "principle": "SRP", "category": "architecture", "assessment": "Too many responsibilities."}"#;
        let (severity, principle, category, assessment) = parse_assessment(output);
        assert_eq!(severity, 8);
        assert_eq!(principle, "SRP");
        assert_eq!(category, "architecture");
        assert_eq!(assessment, "Too many responsibilities.");
    }

    #[test]
    fn parse_assessment_handles_surrounding_text() {
        let output = "Here is my assessment:\n{\"severity\": 3, \"principle\": \"naming\", \"category\": \"naming\", \"assessment\": \"Poor names.\"}\nDone.";
        let (severity, principle, _, _) = parse_assessment(output);
        assert_eq!(severity, 3);
        assert_eq!(principle, "naming");
    }

    #[test]
    fn parse_assessment_fallback_on_invalid_json() {
        let output = "This is not JSON at all";
        let (severity, principle, category, _) = parse_assessment(output);
        assert_eq!(severity, 5);
        assert_eq!(principle, "unknown");
        assert_eq!(category, "conventions");
    }
}
