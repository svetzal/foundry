//! Opt-in live experiment. No daemon, work item store or action executor.
//! - `cargo run -p foundryd --example executive_session -- codex`
//! - `cargo run -p foundryd --example executive_session -- claude`
use anyhow::{Context, Result, bail, ensure};
use foundry_blocks::{
    agent_stream::ProcessAgentStreamRunner,
    gateway::{
        AgentAccess, AgentGateway, AgentProvider, AgentRequest, ClaudeAgentGateway,
        CodexAgentGateway, ModelTier, ProcessShellGateway, ProviderModels, ReasoningEffort,
        RoutingAgentGateway,
    },
};
use serde_json::Value;
use std::{sync::Arc, time::Duration};
use tokio::time::timeout;

fn verify(answer: &str, case: &str, expected: &str) -> Result<()> {
    let value: Value =
        serde_json::from_str(answer.trim().trim_start_matches("```json").trim_end_matches("```"))?;
    ensure!(
        value["action"] == expected
            && value["detail"].as_str().is_some_and(|s| s.contains(case))
            && value["target"] == if expected == "watch" { case } else { "" },
        "wrong assessment for {expected}: {value}"
    );
    Ok(())
}

async fn experiment(provider: &str) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (provider, model) = match provider {
        "claude" => (AgentProvider::Claude, "haiku"),
        "codex" => (AgentProvider::Codex, "gpt-6-luna"),
        _ => bail!("choose codex or claude"),
    };
    let mut conversation = None;
    let case = format!("work-{}", uuid::Uuid::new_v4().simple());
    let first = format!(
        r#"You are Foundry's operations executive. Investigate only. Never use tools. For each update return only JSON {{"action":"watch or report","detail":"one sentence including the exact work item ID","target":"exact ID when watching, otherwise empty string"}}. For a running retry set action to watch and target to its ID. On success set action to report and target to the empty string. Always repeat the exact full ID in detail, including in the final report. Work item {case} has a retry running."#
    );
    for (prompt, expected) in [
        (first.as_str(), "watch"),
        ("Update: that retry finished successfully. Reassess.", "report"),
    ] {
        // Rebuild the entire gateway between turns. Only the provider ID crosses this boundary.
        let mut models = ProviderModels::default_for(provider);
        models.models.insert(ModelTier::Fast, model.into());
        let (tx, _) = tokio::sync::broadcast::channel(8);
        let logs = dir.path().join("logs");
        let shell = Arc::new(ProcessShellGateway);
        let runner = Arc::new(ProcessAgentStreamRunner);
        let backend: Arc<dyn AgentGateway> = match provider {
            AgentProvider::Codex => Arc::new(
                CodexAgentGateway::new_with_streaming(shell, runner, logs, tx).with_models(models),
            ),
            AgentProvider::Claude => Arc::new(
                ClaudeAgentGateway::new_with_streaming(shell, runner, logs, tx).with_models(models),
            ),
        };
        let router = RoutingAgentGateway::new([(provider, backend)].into(), provider);
        let request = AgentRequest {
            prompt: prompt.into(),
            project: "system".into(),
            working_dir: dir.path().into(),
            access: AgentAccess::ReadOnly,
            tier: ModelTier::Fast,
            effort: ReasoningEffort::Low,
            agent_file: None,
            provider: Some(provider),
            env: vec![("FOUNDRY_AGENT_STAGE".into(), "executive".into())],
            timeout: Duration::from_secs(60),
            trace_id: Some(case.clone()),
            requires_json: true,
        };
        let previous = conversation.clone();
        let result = router.assess(&request, &mut conversation).await?;
        ensure!(result.success, "assessment failed: {}", result.stderr);
        ensure!(
            conversation.is_some() && (previous.is_none() || previous == conversation),
            "missing or changed conversation"
        );
        verify(&result.stdout, &case, expected)?;
        println!("{provider} verified {expected} for {case}");
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let provider = std::env::args().nth(1).context("choose codex or claude")?;
    timeout(Duration::from_secs(120), experiment(&provider)).await?
}

#[cfg(test)]
mod tests {
    use super::verify;

    #[test]
    fn a_watch_must_name_the_running_item() {
        let watch = r#"{"action":"watch","detail":"retry on work-a","target":"work-a"}"#;
        assert!(verify(watch, "work-a", "watch").is_ok());
        assert!(verify(&watch.replace("\"work-a\"", "\"work-b\""), "work-a", "watch").is_err());
        assert!(verify(watch, "work-a", "report").is_err());
    }

    #[test]
    fn a_report_must_recall_the_case_without_targeting_more_work() {
        let report = r#"{"action":"report","detail":"work-a succeeded","target":""}"#;
        assert!(verify(report, "work-a", "report").is_ok());
        assert!(verify(report, "work-b", "report").is_err());
        assert!(verify(&report.replace("\"\"", "\"work-a\""), "work-a", "report").is_err());
        assert!(verify("success", "work-a", "report").is_err());
        assert!(verify(&report.replace("report", "dispatch"), "work-a", "report").is_err());
    }
}
