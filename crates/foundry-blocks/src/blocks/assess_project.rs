use std::path::PathBuf;
use std::sync::Arc;

use foundry_sdk::event::{Event, EventType};
use foundry_sdk::payload::{AssessmentCompletedPayload, ChainContext, PreflightCompletedPayload};
use foundry_sdk::registry::Registry;
use foundry_sdk::task_block::{BlockKind, TaskBlock, TaskBlockResult};
use foundry_sdk::workflow::WorkflowType;

use crate::gateway::{AgentGateway, AgentProvider, ProcessShellGateway, ShellGateway};

use super::adopted_intents::{self, NotHeldIntent};
use super::{
    ReadOnlyAgentSpec, TriggerContext, fold_agent_outcome, invoke_reasoning_agent,
    invoke_summary_agent,
};

agent_execution_block! {
    /// Identifies what to correct next in the project.
    ///
    /// When the project has `.intent/codebase.ttl`, runs `assay check --json`
    /// and lets the agent pick one of the adopted intents that are not held.
    /// Without such an intent, the agent names the most-violated engineering
    /// principle by its own judgement.
    ///
    /// Observer — sinks on `PreflightCompleted` (filters for iterate workflow + passed only).
    /// Uses `AgentGateway` with `Reasoning` capability and `ReadOnly` access for the
    /// assessment, then `Quick` capability for generating a kebab-case audit filename.
    /// Emits `AssessmentCompleted` with severity, principle, category, prose, and audit name.
    pub struct AssessProject
}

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
        let shell = Arc::clone(&self.shell);

        let provider = super::chain_agent_provider(&payload);

        Box::pin(async move {
            let project_path = PathBuf::from(&entry.path);
            let agent_file = super::resolve_agent_file(&entry.agent);

            let (intents, check_problem) =
                match adopted_intents::not_held(&*shell, &project_path).await {
                    Ok(intents) => (intents, String::new()),
                    Err(reason) => {
                        tracing::warn!(
                            project = %project,
                            reason = %reason,
                            "adopted intents not checked, assessing without them"
                        );
                        (vec![], format!(" (adopted intents not checked: {reason})"))
                    }
                };

            let answer = match run_assessment_agent(
                &agent,
                &project,
                ReadOnlyAgentSpec {
                    prompt: build_assessment_prompt(&project, &intents),
                    working_dir: project_path.clone(),
                    agent_file: agent_file.clone(),
                    provider,
                    timeout: entry.timeout(),
                    trace_id: trace_id.clone(),
                    requires_json: true,
                },
            )
            .await
            {
                Ok(v) => v,
                Err(err) => {
                    return Ok(TaskBlockResult::failure(format!(
                        "agent unavailable: {err}{check_problem}"
                    )));
                }
            };
            let Assessment {
                severity,
                principle,
                category,
                details,
                intent,
            } = bind_to_intents(&project, answer, &intents);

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
                intent = intent.as_deref(),
                audit_name = %audit_name,
                "assessment completed"
            );

            let chain = ChainContext::extract_from(&payload);
            super::emit_result(
                format!("{project}: assessed — severity {severity}, {principle}{check_problem}"),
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
                    assessment: details,
                    audit_name: Some(audit_name.clone()),
                    workflow: WorkflowType::Iterate.to_string(),
                    intent,
                    chain,
                },
            )
        })
    }
}

/// What the assessment decided to correct next.
#[derive(Debug, PartialEq, Eq)]
struct Assessment {
    severity: i64,
    principle: String,
    category: String,
    details: String,
    /// The key of an intent, as the agent gave it until [`bind_to_intents`].
    intent: Option<String>,
}

impl Assessment {
    /// An assessment without a judgement of its own, for an answer that gives none.
    fn unjudged(details: String) -> Self {
        Self {
            severity: 5,
            principle: "unknown".to_string(),
            category: "conventions".to_string(),
            details,
            intent: None,
        }
    }
}

/// Tie the agent's answer to the intents it had to pick from, and add what the
/// check found. An answer that names none of them is about something else, so the
/// first intent of the list takes its place. Without intents, the answer stands
/// and names no intent.
fn bind_to_intents(project: &str, answer: Assessment, intents: &[NotHeldIntent]) -> Assessment {
    let Some(first) = intents.first() else {
        return Assessment {
            intent: None,
            ..answer
        };
    };
    if let Some(chosen) = adopted_intents::named(intents, answer.intent.as_deref()) {
        return Assessment {
            principle: chosen.title.clone(),
            details: format!("{}\n\n{}", answer.details, chosen.evidence()),
            intent: Some(chosen.key.clone()),
            ..answer
        };
    }
    tracing::warn!(
        project = %project,
        answered = answer.intent.as_deref(),
        answer = %answer.details,
        intent = %first.key,
        "assessment named no intent of the list, taking the first"
    );
    Assessment {
        principle: first.title.clone(),
        intent: Some(first.key.clone()),
        ..Assessment::unjudged(first.evidence())
    }
}

fn build_assessment_prompt(project: &str, intents: &[NotHeldIntent]) -> String {
    if !intents.is_empty() {
        return adopted_intents::assessment_prompt(project, intents);
    }
    super::json_output_prompt(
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
    )
}

async fn run_assessment_agent(
    agent: &Arc<dyn AgentGateway>,
    project: &str,
    spec: ReadOnlyAgentSpec,
) -> anyhow::Result<Assessment> {
    let outcome = invoke_reasoning_agent(agent.as_ref(), project, spec, "assess project").await;

    fold_agent_outcome(
        outcome,
        project,
        "assess project",
        |stdout| Ok(parse_assessment(&stdout)),
        |ns| {
            if ns.unavailable {
                Err(anyhow::anyhow!(ns.error))
            } else {
                Ok(Assessment::unjudged(ns.error))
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
fn parse_assessment(output: &str) -> Assessment {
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
        let details = json
            .get("assessment")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        let intent = json.get("intent").and_then(serde_json::Value::as_str).map(str::to_string);
        Assessment {
            severity,
            principle,
            category,
            details,
            intent,
        }
    } else {
        // Fallback: use first line as assessment
        let first_line = output.lines().next().unwrap_or("assessment failed");
        Assessment::unjudged(first_line.to_string())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, RwLock};

    use foundry_sdk::event::{Event, EventType};
    use foundry_sdk::registry::Registry;
    use foundry_sdk::task_block::TaskBlock;
    use foundry_sdk::throttle::Throttle;

    use crate::gateway::fakes::{FakeAgentGateway, FakeShellGateway};
    use crate::gateway::{AgentAccess, AgentResponse, ModelTier, ReasoningEffort};
    use crate::shell::CommandResult;
    use foundry_sdk::gateway::fakes::{exited, printed};
    use foundry_sdk::task_block::TaskBlockResult;

    use super::super::test_helpers;
    use super::{AssessProject, Assessment, build_assessment_prompt, parse_assessment};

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
        let Assessment {
            severity,
            principle,
            category,
            details,
            ..
        } = parse_assessment(output);
        assert_eq!(severity, 8);
        assert_eq!(principle, "SRP");
        assert_eq!(category, "architecture");
        assert_eq!(details, "Too many responsibilities.");
    }

    #[test]
    fn parse_assessment_handles_surrounding_text() {
        let output = "Here is my assessment:\n{\"severity\": 3, \"principle\": \"naming\", \"category\": \"naming\", \"assessment\": \"Poor names.\"}\nDone.";
        let Assessment {
            severity,
            principle,
            ..
        } = parse_assessment(output);
        assert_eq!(severity, 3);
        assert_eq!(principle, "naming");
    }

    #[test]
    fn parse_assessment_fallback_on_invalid_json() {
        let output = "This is not JSON at all";
        let Assessment {
            severity,
            principle,
            category,
            ..
        } = parse_assessment(output);
        assert_eq!(severity, 5);
        assert_eq!(principle, "unknown");
        assert_eq!(category, "conventions");
    }

    // --- adopted intents ---

    const TWO_NOT_HELD: &str = r#"{"intents": [
        {"key": "a/errors", "title": "Use typed errors", "group": "adopted_not_held",
         "observation": {"note": "2 functions", "findings": [
            {"path": "src/a.rs", "line": 4, "detail": "returns a string"}]}},
        {"key": "b/lints", "title": "Centralize lints", "group": "adopted_not_held",
         "observation": {"note": null, "findings": [
            {"path": "Cargo.toml", "line": null, "detail": "no lint policy"}]}}
    ]}"#;

    /// Assess a project that has intent records, with `check` as the answer of
    /// `assay` and `answer` as that of the assessment agent. Also gives the prompt.
    async fn assess(
        check: impl Fn() -> anyhow::Result<CommandResult> + Send + Sync + 'static,
        answer: &str,
    ) -> (TaskBlockResult, String) {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        foundry_sdk::files::create_dir_all(dir.path().join(".intent")).unwrap();
        foundry_sdk::files::write(dir.path().join(".intent/codebase.ttl"), "").unwrap();
        let said = |stdout: &str| AgentResponse {
            stdout: stdout.to_string(),
            stderr: String::new(),
            exit_code: 0,
            success: true,
            failure: None,
        };
        let agent = FakeAgentGateway::sequence(vec![said(answer), said("fix-it")]);
        let block = AssessProject::with_gateways(
            agent.clone(),
            test_helpers::registry_with_project("my-project", dir.path().to_str().unwrap()),
            FakeShellGateway::answering(move |_| check()),
        );
        let trigger = test_event!(EventType::PreflightCompleted, "my-project", {
            "project": "my-project",
            "workflow": "iterate",
            "all_passed": true,
            "required_passed": true,
            "results": [],
        });

        let result = block.execute(&trigger).await.unwrap();

        let prompt = agent.invocations()[0].prompt.clone();
        (result, prompt)
    }

    #[tokio::test]
    async fn the_agent_picks_one_of_the_adopted_intents_that_are_not_held() {
        // Exit code 1 says that an intent is broken; the report still counts.
        let (result, prompt) = assess(
            || {
                Ok(CommandResult {
                    exit_code: 1,
                    success: false,
                    ..printed(TWO_NOT_HELD)
                })
            },
            r#"{"intent": "b/lints", "severity": 2, "category": "conventions", "assessment": "Lints are scattered."}"#,
        )
        .await;

        assert!(prompt.contains("- `a/errors`: Use typed errors"), "{prompt}");
        assert!(prompt.contains("- `b/lints`: Centralize lints"), "{prompt}");
        let payload = &result.events[0].payload;
        assert_eq!(payload["intent"], "b/lints");
        assert_eq!(payload["principle"], "Centralize lints");
        assert_eq!(payload["severity"], 2);
        assert_eq!(
            payload["assessment"],
            "Lints are scattered.\n\nFound by `assay check`:\nPlaces:\n- Cargo.toml: no lint policy"
        );
        assert_eq!(result.summary, "my-project: assessed — severity 2, Centralize lints");
    }

    #[tokio::test]
    async fn an_answer_outside_the_list_becomes_the_first_intent_with_its_evidence() {
        for answer in [
            r#"{"intent": "c/other", "severity": 9, "principle": "DRY", "category": "duplication", "assessment": "Copies."}"#,
            r#"{"severity": 9, "principle": "DRY", "category": "duplication", "assessment": "Copies."}"#,
            "no JSON at all",
        ] {
            let (result, _) = assess(|| Ok(printed(TWO_NOT_HELD)), answer).await;

            let payload = &result.events[0].payload;
            assert_eq!(payload["intent"], "a/errors", "{answer}");
            assert_eq!(payload["principle"], "Use typed errors", "{answer}");
            assert_eq!(
                payload["assessment"],
                "Found by `assay check`:\nNote: 2 functions\nPlaces:\n- src/a.rs:4: returns a string",
                "{answer}"
            );
        }
    }

    const OWN_JUDGEMENT: &str = r#"{"intent": "a/errors", "severity": 7, "principle": "DRY", "category": "duplication", "assessment": "Copies."}"#;

    #[tokio::test]
    async fn a_check_that_gives_no_answer_is_reported_and_the_assessment_goes_on() {
        type Check = fn() -> anyhow::Result<CommandResult>;
        let checks: [(Check, &str); 3] = [
            (|| Err(anyhow::anyhow!("failed to spawn command: assay")), "failed to spawn"),
            (|| Err(anyhow::anyhow!("command timed out after 600.0s: assay")), "timed out"),
            (|| Ok(exited(2, "error: no catalogue is named")), "no catalogue is named"),
        ];
        for (check, reason) in checks {
            let (result, prompt) = assess(check, OWN_JUDGEMENT).await;

            assert!(result.success);
            assert!(result.summary.contains("adopted intents not checked"), "{}", result.summary);
            assert!(result.summary.contains(reason), "{}", result.summary);
            assert_eq!(prompt, build_assessment_prompt("my-project", &[]));
            assert_eq!(result.events[0].payload["principle"], "DRY");
            assert!(result.events[0].payload.get("intent").is_none());
        }
    }

    #[tokio::test]
    async fn with_every_adopted_intent_held_the_assessment_is_the_agents_own() {
        let (result, prompt) = assess(|| Ok(printed(r#"{"intents": []}"#)), OWN_JUDGEMENT).await;

        assert_eq!(prompt, build_assessment_prompt("my-project", &[]));
        assert!(prompt.contains("identify the single most-violated engineering principle"));
        assert_eq!(result.events[0].payload["assessment"], "Copies.");
        assert!(result.events[0].payload.get("intent").is_none());
        assert_eq!(result.summary, "my-project: assessed — severity 7, DRY");
    }
}
