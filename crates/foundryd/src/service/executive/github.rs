//! The executive can select a question, never a URL, hostname, HTTP method or filter.
use foundry_sdk::gateway::redact_secrets;
use serde_json::{Value, json};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command};

const REPO: &str = "{full_name,private,default_branch,archived,owner_type:.owner.type}";
const RUNS: &str = "{total_count,runs:[.workflow_runs[]|{id,name,head_branch,head_sha,event,status,conclusion,created_at}]}";
const JOBS: &str = "{total_count,jobs:[.jobs[]|{name,status,conclusion,labels,runner_name,runner_group_name,failed_steps:[.steps[]?|select(.conclusion==\"failure\")|.name]}]}";
const GROUPS: &str = "{total_count,groups:[.runner_groups[]|{id,name,visibility,allows_public_repositories,restricted_to_workflows,selected_workflows}]}";
const RUNNERS: &str =
    "{total_count,runners:[.runners[]|{name,os,status,busy,labels:[.labels[].name]}]}";

pub(super) async fn lookup(root: &Path, query: &str) -> Result<String, String> {
    tokio::time::timeout(Duration::from_secs(20), async {
        let origin = read(
            Command::new("git")
                .current_dir(root)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .args([
                    "--git-dir=.git",
                    "config",
                    "--local",
                    "--no-includes",
                    "--get",
                    "remote.origin.url",
                ]),
        )
        .await?;
        let result = investigate(&origin, query, api).await?.to_string();
        let mut output = redact_secrets(&result);
        if output.len() > 5900 {
            output.truncate(output.floor_char_boundary(5900));
            output.push_str(" [partial GitHub response]");
        }
        Ok(output)
    })
    .await
    .map_err(|_| "GitHub evidence timed out".to_owned())?
}

fn repository(origin: &str) -> Option<(&str, &str)> {
    let origin = origin.trim_end().trim_end_matches('/');
    let path = [
        "git@github.com:",
        "https://github.com/",
        "ssh://git@github.com/",
    ]
    .into_iter()
    .find_map(|prefix| origin.strip_prefix(prefix))?;
    let (owner, name) = path.strip_suffix(".git").unwrap_or(path).split_once('/')?;
    let valid = |s: &str| {
        !matches!(s, "" | "." | "..")
            && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    (valid(owner) && valid(name)).then_some((owner, name))
}

async fn investigate(
    origin: &str,
    query: &str,
    get: impl AsyncFn(String, &str) -> Result<Value, String>,
) -> Result<Value, String> {
    let (owner, name) = repository(origin).ok_or("Expected a github.com repository origin")?;
    let repo = format!("repos/{owner}/{name}");
    match query.split_whitespace().collect::<Vec<_>>().as_slice() {
        ["repo"] => get(repo, REPO).await,
        ["runs"] => get(format!("{repo}/actions/runs?per_page=15"), RUNS).await,
        ["run", id] if id.bytes().all(|b| b.is_ascii_digit()) && id.parse::<u64>().is_ok() => {
            get(format!("{repo}/actions/runs/{id}/jobs?per_page=50"), JOBS).await
        }
        ["runners"] => {
            let mut facts = json!({"repository": get(repo.clone(), REPO).await?});
            facts["repository_runners"] =
                evidence(get(format!("{repo}/actions/runners?per_page=100"), RUNNERS).await);
            if facts["repository"]["owner_type"] == "Organization" {
                let groups = format!("orgs/{owner}/actions/runner-groups");
                let mut visible = evidence(
                    get(format!("{groups}?visible_to_repository={name}&per_page=4"), GROUPS).await,
                );
                if let Some(list) = visible["groups"].as_array_mut() {
                    for group in list {
                        if let Some(id) = group["id"].as_u64() {
                            group["inventory"] = evidence(
                                get(format!("{groups}/{id}/runners?per_page=100"), RUNNERS).await,
                            );
                        }
                    }
                }
                facts["visible_organization_groups"] = visible;
            }
            Ok(facts)
        }
        _ => Err("Use repo, runners, runs or run <numeric id>".into()),
    }
}

fn evidence(result: Result<Value, String>) -> Value {
    result.unwrap_or_else(|error| json!({"unavailable":error}))
}

async fn api(endpoint: String, filter: &str) -> Result<Value, String> {
    let data = read(Command::new("gh").args([
        "api",
        "--hostname",
        "github.com",
        "--method",
        "GET",
        &endpoint,
        "--jq",
        filter,
    ]))
    .await?;
    serde_json::from_str(&data).map_err(|_| "Invalid GitHub response".into())
}

// Keep credentials, error bodies and raw remote URLs out of agent-visible failures.
async fn read(command: &mut Command) -> Result<String, String> {
    let mut child = command
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "Could not start Git or gh")?;
    let mut bytes = Vec::new();
    child
        .stdout
        .take()
        .ok_or("Missing command output")?
        .take(32_769)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| "Could not read evidence")?;
    if bytes.len() > 32_768 {
        return Err("GitHub evidence exceeds 32 KiB".into());
    }
    if !child.wait().await.is_ok_and(|status| status.success()) {
        return Err(read_error(&bytes));
    }
    String::from_utf8(bytes).map_err(|_| "Invalid UTF-8 evidence".into())
}

fn read_error(bytes: &[u8]) -> String {
    let body = serde_json::from_slice::<Value>(bytes).unwrap_or_default();
    let reason = match body["status"].as_str() {
        Some("403") => "GitHub HTTP 403. Check permissions or API rate limits",
        Some("404") => "GitHub HTTP 404. Missing resource or insufficient visibility",
        Some("401") => "GitHub HTTP 401. Check gh authentication",
        _ => "Read failed. Check origin, gh authentication and access",
    };
    reason.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_reports_status_without_echoing_api_or_git_output() {
        let message = read_error(br#"{"status":"403","message":"private text"}"#);
        assert!(message.contains("403"));
        assert!(!message.contains("private text"));
        assert!(!read_error(b"https://secret@github.com/org/repo").contains("secret"));
    }

    #[tokio::test]
    async fn history_and_failed_steps_stay_in_the_registered_repository() {
        let origin = "git@github.com:org/project.git";
        let get = async |path: String, _: &str| match path.as_str() {
            "repos/org/project/actions/runs?per_page=15" => Ok(json!({"runs":[{"id":125}]})),
            "repos/org/project/actions/runs/125/jobs?per_page=50" => {
                Ok(json!({"jobs":[{"failed_steps":["Build"]}]}))
            }
            _ => Err("unavailable".into()),
        };
        let Ok(history) = investigate(origin, "runs", get).await else {
            panic!()
        };
        let Ok(run) = investigate(origin, &format!("run {}", history["runs"][0]["id"]), get).await
        else {
            panic!()
        };
        assert_eq!(run["jobs"][0]["failed_steps"][0], "Build");
    }

    #[tokio::test]
    async fn refuses_unrelated_hosts_path_escapes_and_free_form_requests() {
        for origin in [
            "https://github.com.evil/a/b",
            "git@github.com:../b",
            "https://github.com/a/b?x",
            "https://github.com/a/b/c",
            "https://token@github.com/a/b",
        ] {
            assert!(
                investigate(origin, "repo", async |_, _| panic!("unexpected API access"))
                    .await
                    .is_err()
            );
        }
        for command in [
            "run 1/cancel",
            "run -1",
            "repo --method POST",
            "run 2 3",
            "run",
        ] {
            assert!(
                investigate("git@github.com:a/b.git", command, async |_, _| panic!(
                    "unexpected API access"
                ))
                .await
                .is_err()
            );
        }
    }

    #[tokio::test]
    async fn organization_denial_preserves_repository_evidence_without_claiming_no_runners() {
        let result = investigate("https://github.com/Org/Repo.git", "runners", async |path, _| {
            match path.as_str() {
                "repos/Org/Repo" => Ok(json!({"private":true,"owner_type":"Organization"})),
                "repos/Org/Repo/actions/runners?per_page=100" => {
                    Ok(json!({"runners":[{"labels":["vm"]}]}))
                }
                _ => Err("Forbidden".into()),
            }
        })
        .await;
        let Ok(result) = result else {
            panic!("lost repository facts")
        };
        assert_eq!(result["repository"]["private"], true);
        assert_eq!(result["repository_runners"]["runners"][0]["labels"][0], "vm");
        assert_eq!(result["visible_organization_groups"]["unavailable"], "Forbidden");
    }

    #[tokio::test]
    async fn reports_only_groups_visible_to_the_caller_with_workflow_restrictions_and_labels() {
        let result = investigate("ssh://git@github.com/Org/Repo", "runners", async |path, _| {
            match path.as_str() {
                "repos/Org/Repo" => Ok(json!({"owner_type":"Organization"})),
                "orgs/Org/actions/runner-groups?visible_to_repository=Repo&per_page=4" => {
                    Ok(json!({"groups":[{"id":5,"restricted_to_workflows":true}]}))
                }
                "orgs/Org/actions/runner-groups/5/runners?per_page=100" => {
                    Ok(json!({"runners":[{"labels":["arm64"]}]}))
                }
                _ => Err("denied".into()),
            }
        })
        .await;
        let Ok(result) = result else {
            panic!("lost organization facts")
        };
        let group = &result["visible_organization_groups"]["groups"][0];
        assert_eq!(group["restricted_to_workflows"], true);
        assert_eq!(group["inventory"]["runners"][0]["labels"][0], "arm64");
    }
}
