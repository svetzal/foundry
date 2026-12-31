//! Opt-in live experiment. No daemon, work item store or action executor.
//! - `cargo run -p foundryd --example executive_session -- codex`
//! - `cargo run -p foundryd --example executive_session -- claude`
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{ChildStdin, ChildStdout, Command},
    time::timeout,
};

struct Session {
    input: ChildStdin,
    output: Lines<BufReader<ChildStdout>>,
}

impl Session {
    async fn send(&mut self, message: Value) -> Result<()> {
        self.input.write_all(format!("{message}\n").as_bytes()).await?;
        Ok(())
    }

    async fn read(&mut self) -> Result<Value> {
        let line = self.output.next_line().await?.context("agent disconnected")?;
        Ok(serde_json::from_str(&line)?)
    }

    async fn rpc(&mut self, id: u8, method: &str, params: Value) -> Result<Value> {
        self.send(json!({"id":id,"method":method,"params":params})).await?;
        loop {
            let event = self.read().await?;
            ensure!(
                event.get("method").is_none() || event.get("id").is_none(),
                "unexpected server request"
            );
            if event["id"] == id {
                return event
                    .get("result")
                    .cloned()
                    .with_context(|| format!("{method} failed: {}", event["error"]["code"]));
            }
        }
    }

    async fn codex_thread(&mut self, dir: &Path) -> Result<String> {
        self.rpc(
            1,
            "initialize",
            json!({"clientInfo":{"name":"foundry_experiment","version":"1"}}),
        )
        .await?;
        self.send(json!({"method":"initialized"})).await?;
        let account = self.rpc(2, "account/read", json!({"refreshToken":false})).await?;
        ensure!(account["account"]["type"] == "chatgpt", "expected ChatGPT login");
        let start = self.rpc(3,"thread/start",json!({
            "cwd":dir,"model":"gpt-6-luna","ephemeral":true,"sandbox":"read-only",
            "approvalPolicy":"never","baseInstructions":"Answer the user's synthetic assessment. Never use tools."
        })).await?;
        Ok(start["thread"]["id"].as_str().context("missing thread")?.to_owned())
    }

    async fn codex_turn(&mut self, thread: &str, id: u8, prompt: &str) -> Result<String> {
        let start = self
            .rpc(
                id,
                "turn/start",
                json!({"threadId":thread,"effort":"low","input":[{"type":"text","text":prompt}]}),
            )
            .await?;
        let turn = start["turn"]["id"].as_str().context("missing turn")?;
        let mut answer = None;
        loop {
            let event = self.read().await?;
            ensure!(event.get("id").is_none(), "unexpected Codex request");
            let p = &event["params"];
            if p["threadId"] != thread {
                continue;
            }
            match event["method"].as_str() {
                Some("item/completed")
                    if p["turnId"] == turn && p["item"]["type"] == "agentMessage" =>
                {
                    answer = p["item"]["text"].as_str().map(str::to_owned);
                }
                Some("turn/completed") if p["turn"]["id"] == turn => {
                    ensure!(
                        p["turn"]["status"] == "completed",
                        "failed turn: {}",
                        p["turn"]["status"]
                    );
                    return answer.context("no assessment");
                }
                _ => {}
            }
        }
    }

    async fn claude_turn(&mut self, prompt: &str, session: &mut Option<String>) -> Result<String> {
        self.send(json!({"type":"user","message":{"role":"user","content":prompt}}))
            .await?;
        loop {
            let event = self.read().await?;
            if event["type"] == "result" {
                ensure!(
                    event["subtype"] == "success" && event["is_error"] == false,
                    "Claude failed: {}",
                    event["subtype"]
                );
                let id = event["session_id"].as_str().context("missing Claude session")?;
                ensure!(
                    session.get_or_insert_with(|| id.to_owned()) == id,
                    "Claude changed session"
                );
                return Ok(event["result"].as_str().context("missing result")?.to_owned());
            }
        }
    }
}

fn verify(answer: &str, case: &str, expected: &str) -> Result<()> {
    let value: Value =
        serde_json::from_str(answer.trim().trim_start_matches("```json").trim_end_matches("```"))?;
    ensure!(
        value["action"] == expected
            && value["detail"].as_str().is_some_and(|s| s.contains(case))
            && value["target"] == if expected == "watch" { case } else { "" },
        "wrong assessment for {expected}"
    );
    Ok(())
}

async fn experiment(provider: &str) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut command = match provider {
        "codex" => {
            let mut c = Command::new("codex");
            c.arg("app-server");
            c
        }
        "claude" => {
            let auth = Command::new("claude").args(["auth", "status", "--json"]).output().await?;
            let status: Value = serde_json::from_slice(&auth.stdout)?;
            ensure!(
                auth.status.success()
                    && status["authMethod"] == "claude.ai"
                    && status["loggedIn"] == true,
                "expected Claude subscription login"
            );
            let mut c = Command::new("claude");
            c.args([
                "-p",
                "--verbose",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--model",
                "haiku",
                "--tools",
                "",
                "--strict-mcp-config",
                "--disable-slash-commands",
                "--no-session-persistence",
                "--max-budget-usd",
                "0.30",
                "--system-prompt",
                "Answer the user's synthetic assessment. Never use tools.",
            ]);
            c
        }
        _ => bail!("choose codex or claude"),
    };
    let mut child = command
        .current_dir(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut session = Session {
        input: child.stdin.take().context("stdin")?,
        output: BufReader::new(child.stdout.take().context("stdout")?).lines(),
    };
    let thread = if provider == "codex" {
        Some(session.codex_thread(dir.path()).await?)
    } else {
        None
    };
    let mut claude_id = None;
    let case = format!("work-{}", uuid::Uuid::new_v4().simple());
    let first = format!(
        r#"You are Foundry's operations executive. Investigate only. Never use tools. For each update return only JSON {{"action":"watch or report","detail":"one sentence including the exact work item ID","target":"exact ID when watching, otherwise empty string"}}. Watch a running retry. Report the outcome once finished. Work item {case} has a retry running."#
    );
    for (id, prompt, expected) in [
        (4, first.as_str(), "watch"),
        (5, "Update: that retry finished successfully. Reassess.", "report"),
    ] {
        let answer = match &thread {
            Some(t) => session.codex_turn(t, id, prompt).await?,
            None => session.claude_turn(prompt, &mut claude_id).await?,
        };
        verify(&answer, &case, expected)?;
        println!("{provider} verified {expected} for {case}");
    }
    drop(session);
    child.wait().await?;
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
