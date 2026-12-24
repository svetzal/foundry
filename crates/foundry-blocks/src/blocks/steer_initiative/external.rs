use foundry_sdk::files::FileProbe as _;
use foundry_sdk::gateway::CommandResult;
use foundry_sdk::initiative::derive::IntentProjection;
use foundry_sdk::initiative::{Initiative, SteeringExternalContext, SteeringRepositoryIdentity};
use foundry_sdk::registry::Registry;
use std::path::Path;

/// Runs one read-only command in a directory, as [`process`] does.
pub(super) type Commands =
    dyn Fn(&Path, &str, &[&str]) -> anyhow::Result<CommandResult> + Send + Sync;

/// Run a real command and wait for it.
pub(super) fn process(
    root: &Path,
    executable: &str,
    args: &[&str],
) -> anyhow::Result<CommandResult> {
    let output = std::process::Command::new(executable).args(args).current_dir(root).output()?;
    Ok(CommandResult {
        stdout: String::from_utf8(output.stdout)?,
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        exit_code: output.status.code().unwrap_or(-1),
        success: output.status.success(),
    })
}

fn command(
    commands: &Commands,
    root: &Path,
    executable: &str,
    args: &[&str],
) -> anyhow::Result<String> {
    let result = commands(root, executable, args)?;
    if !result.success {
        anyhow::bail!(
            "cannot validate steering evidence: {executable} failed (exit status: {})",
            result.exit_code
        );
    }
    Ok(result.stdout)
}
fn projection(commands: &Commands, root: &Path) -> anyhow::Result<String> {
    for path in [
        ".et/projection.json",
        ".alloy/projections/et.json",
        ".alloy/projections/epilogue.json",
    ] {
        let result = commands(root, "git", &["show", &format!("HEAD:{path}")])?;
        if result.success {
            return Ok(serde_json::to_string(&serde_json::from_str::<IntentProjection>(
                &result.stdout,
            )?)?);
        }
    }
    let projection = IntentProjection {
        goals: serde_json::from_str(&command(
            commands,
            root,
            "et",
            &["list", "goals", "--all", "--json"],
        )?)?,
        interactions: serde_json::from_str(&command(
            commands,
            root,
            "et",
            &["list", "interactions", "--all", "--json"],
        )?)?,
        journeys: serde_json::from_str(&command(
            commands,
            root,
            "et",
            &["list", "journeys", "--all", "--json"],
        )?)?,
    };
    Ok(serde_json::to_string(&projection)?)
}

pub fn capture(
    initiative: &Initiative,
    registry: &Registry,
) -> anyhow::Result<SteeringExternalContext> {
    capture_with(&process, initiative, registry)
}

/// [`capture`], reading repositories and intent through `commands`.
pub(super) fn capture_with(
    commands: &Commands,
    initiative: &Initiative,
    registry: &Registry,
) -> anyhow::Result<SteeringExternalContext> {
    let mut repositories = Vec::new();
    for project in &initiative.projects {
        let entry = registry
            .find_project(project)
            .ok_or_else(|| anyhow::anyhow!("initiative project is no longer registered"))?;
        let root = Path::new(&entry.path).resolved()?;
        let branch = format!("refs/heads/{}", entry.branch);
        repositories.push(SteeringRepositoryIdentity {
            project: project.clone(),
            root: root.to_string_lossy().into_owned(),
            registry: serde_json::to_string(entry)?,
            trunk: command(
                commands,
                &root,
                "git",
                &["rev-parse", "--verify", "--end-of-options", &branch],
            )?,
            head: command(commands, &root, "git", &["rev-parse", "--verify", "HEAD"])?,
            status: command(
                commands,
                &root,
                "git",
                &["status", "--porcelain", "--untracked-files=all"],
            )?,
            diff: command(commands, &root, "git", &["diff", "HEAD", "--"])?,
        });
    }
    Ok(SteeringExternalContext {
        repositories,
        derive_source: initiative.derive_source.clone(),
        intent: initiative
            .derive_source
            .as_ref()
            .map(|source| projection(commands, Path::new(&source.repo)))
            .transpose()?,
        brief: initiative.brief.clone(),
        brief_content: initiative
            .brief
            .as_ref()
            .map(|brief| foundry_sdk::files::read_to_string(&brief.path))
            .transpose()?,
    })
}

/// Validate saved external evidence before acquiring any store or ledger lock.
/// Synchronous for durable admission; async callers must use `spawn_blocking`.
pub fn validate_steering_external_context(
    expected: &SteeringExternalContext,
    registry: &Registry,
) -> anyhow::Result<bool> {
    validate_with(&process, expected, registry)
}

/// [`validate_steering_external_context`], reading repositories and intent
/// through `commands`.
pub(super) fn validate_with(
    commands: &Commands,
    expected: &SteeringExternalContext,
    registry: &Registry,
) -> anyhow::Result<bool> {
    // Only current external inputs are read. No initiative persistence format is consumed.
    for repo in &expected.repositories {
        let Some(entry) = registry.find_project(&repo.project) else {
            return Ok(false);
        };
        let root = Path::new(&entry.path).resolved()?;
        if root.to_string_lossy() != repo.root || serde_json::to_string(entry)? != repo.registry {
            return Ok(false);
        }
        let branch = format!("refs/heads/{}", entry.branch);
        if command(commands, &root, "git", &["rev-parse", "--verify", "--end-of-options", &branch])?
            != repo.trunk
            || command(commands, &root, "git", &["rev-parse", "--verify", "HEAD"])? != repo.head
            || command(commands, &root, "git", &["status", "--porcelain", "--untracked-files=all"])?
                != repo.status
            || command(commands, &root, "git", &["diff", "HEAD", "--"])? != repo.diff
        {
            return Ok(false);
        }
    }
    let intent = expected
        .derive_source
        .as_ref()
        .map(|source| projection(commands, Path::new(&source.repo)))
        .transpose()?;
    let brief = expected
        .brief
        .as_ref()
        .map(|brief| foundry_sdk::files::read_to_string(&brief.path))
        .transpose()?;
    Ok(intent == expected.intent && brief == expected.brief_content)
}
