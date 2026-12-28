use foundry_sdk::files::FileProbe as _;
use std::path::Path;

use anyhow::{Result, bail};
use foundry_sdk::registry::{
    InstallConfig, InstallsSkill, ProjectEdits, ProjectEntry, ProjectSpec, Registry, UpdatePolicy,
    parse_installs_skill, parse_stack,
};

use crate::daemon::{DaemonTransport, connect_daemon_required, status_to_anyhow};
use crate::proto::foundry_client::FoundryClient;
use crate::proto::{
    Project, RegistryAddRequest, RegistryEditRequest, RegistryListRequest, RegistryRemoveRequest,
    RegistryShowRequest,
};
use crate::render;

/// Parameters for constructing a `ProjectSpec` from CLI arguments.
// Five action booleans (iterate/maintain/push/audit/release) are inherent to the domain model.
#[allow(clippy::struct_excessive_bools)]
pub struct SpecArgs {
    pub name: String,
    pub path: String,
    pub stack: String,
    pub agent: String,
    pub repo: String,
    pub branch: String,
    pub iterate: bool,
    pub maintain: bool,
    pub push: bool,
    pub audit: bool,
    pub release: bool,
    pub install_command: Option<String>,
    pub install_brew: Option<String>,
    pub notes: Option<String>,
    pub timeout_secs: Option<u64>,
    pub update_policy: Option<String>,
    /// `true`, `false`, or a custom skill-install command.
    pub installs_skill: Option<String>,
}

/// Parameters for constructing `ProjectEdits` from CLI arguments.
pub struct EditArgs {
    pub path: Option<String>,
    pub stack: Option<String>,
    pub agent: Option<String>,
    pub repo: Option<String>,
    pub branch: Option<String>,
    pub skip: Option<String>,
    pub iterate: Option<bool>,
    pub maintain: Option<bool>,
    pub push: Option<bool>,
    pub audit: Option<bool>,
    pub release: Option<bool>,
    pub install_command: Option<String>,
    pub install_brew: Option<String>,
    /// Remove the install configuration entirely.
    pub clear_install: bool,
    pub notes: Option<String>,
    pub timeout_secs: Option<u64>,
    pub update_policy: Option<String>,
    /// `true`, `false`, or a custom skill-install command.
    pub installs_skill: Option<String>,
}

/// `foundry registry init`: a recovery command, so it needs `--offline`.
pub fn init(registry_path: &Path, offline: bool) -> Result<()> {
    if !offline {
        bail!("`foundry registry init` is an offline recovery command; rerun with `--offline`");
    }
    print!("{}", init_offline(registry_path)?);
    Ok(())
}

/// Create an empty registry file, or leave the existing one alone.
pub fn init_offline(registry_path: &Path) -> Result<String> {
    if registry_path.present() {
        return Ok(format!("Registry already exists at {}\n", registry_path.display()));
    }

    let registry = Registry {
        version: 2,
        projects: vec![],
    };
    registry.save(registry_path)?;
    Ok(format!("Created empty registry at {}\n", registry_path.display()))
}

/// `foundry registry list`.
pub async fn list(registry_path: &Path, addr: &str, offline: bool, json: bool) -> Result<()> {
    let output = if offline {
        list_offline(registry_path, json)?
    } else {
        let hint = registry_offline_hint("list");
        list_with(&mut connect_daemon_required(addr, &hint).await?, json).await?
    };
    print!("{output}");
    Ok(())
}

/// The daemon's projects, as text.
pub async fn list_with<T: DaemonTransport>(
    client: &mut FoundryClient<T>,
    json: bool,
) -> Result<String> {
    let response = client
        .registry_list(RegistryListRequest {})
        .await
        .map_err(status_to_anyhow)?
        .into_inner();
    let entries = response.projects.iter().map(project_from_proto).collect::<Result<Vec<_>>>()?;
    projects_text(&entries, json)
}

/// The projects in the registry file, as text.
pub fn list_offline(registry_path: &Path, json: bool) -> Result<String> {
    projects_text(&Registry::load(registry_path)?.projects, json)
}

/// `foundry registry show <name>`.
pub async fn show(registry_path: &Path, addr: &str, offline: bool, name: &str) -> Result<()> {
    let output = if offline {
        show_offline(registry_path, name)?
    } else {
        let hint = registry_offline_hint(&format!("show {name}"));
        show_with(&mut connect_daemon_required(addr, &hint).await?, name).await?
    };
    print!("{output}");
    Ok(())
}

/// The daemon's project `name`, as text.
pub async fn show_with<T: DaemonTransport>(
    client: &mut FoundryClient<T>,
    name: &str,
) -> Result<String> {
    let response = client
        .registry_show(RegistryShowRequest {
            name: name.to_string(),
        })
        .await
        .map_err(status_to_anyhow)?
        .into_inner();
    let project = response
        .project
        .ok_or_else(|| anyhow::anyhow!("daemon returned no project for '{name}'"))?;
    Ok(render::registry::project_detail(&project_from_proto(&project)?))
}

/// The project `name` in the registry file, as text.
pub fn show_offline(registry_path: &Path, name: &str) -> Result<String> {
    let registry = Registry::load(registry_path)?;
    let Some(project) = registry.projects.iter().find(|p| p.name == name) else {
        bail!("Project '{name}' not found in registry");
    };
    Ok(render::registry::project_detail(project))
}

/// `foundry registry add`, from its command-line arguments.
pub async fn add_from_args(
    registry_path: &Path,
    addr: &str,
    offline: bool,
    args: SpecArgs,
) -> Result<()> {
    if offline {
        return add(registry_path, addr, true, spec_from_args(args)?).await;
    }
    add_online(addr, add_request_from_args(args)?).await
}

/// Add the project `spec` describes.
pub async fn add(registry_path: &Path, addr: &str, offline: bool, spec: ProjectSpec) -> Result<()> {
    if offline {
        print!("{}", add_offline(registry_path, spec)?);
        return Ok(());
    }
    add_online(addr, add_request(spec)).await
}

async fn add_online(addr: &str, request: RegistryAddRequest) -> Result<()> {
    let hint = registry_offline_hint(&format!("add --name {}", request.name));
    let output = add_with(&mut connect_daemon_required(addr, &hint).await?, request).await?;
    print!("{output}");
    Ok(())
}

/// Ask the daemon to add a project.
pub async fn add_with<T: DaemonTransport>(
    client: &mut FoundryClient<T>,
    request: RegistryAddRequest,
) -> Result<String> {
    let name = request.name.clone();
    client.registry_add(request).await.map_err(status_to_anyhow)?;
    Ok(added_text(&name))
}

/// Add a project to the registry file, creating the file if there is none.
pub fn add_offline(registry_path: &Path, spec: ProjectSpec) -> Result<String> {
    let name = spec.name.clone();
    let mut registry = load_or_init(registry_path)?;
    registry.add_project(spec).map_err(|e| anyhow::anyhow!("{e}"))?;
    registry.save(registry_path)?;
    Ok(added_text(&name))
}

fn added_text(name: &str) -> String {
    format!("Added project '{name}' to registry.\n")
}

/// `foundry registry remove <name>`.
pub async fn remove(registry_path: &Path, addr: &str, offline: bool, name: &str) -> Result<()> {
    let output = if offline {
        remove_offline(registry_path, name)?
    } else {
        let hint = registry_offline_hint(&format!("remove {name}"));
        remove_with(&mut connect_daemon_required(addr, &hint).await?, name).await?
    };
    print!("{output}");
    Ok(())
}

/// Ask the daemon to remove the project `name`.
pub async fn remove_with<T: DaemonTransport>(
    client: &mut FoundryClient<T>,
    name: &str,
) -> Result<String> {
    client
        .registry_remove(RegistryRemoveRequest {
            name: name.to_string(),
        })
        .await
        .map_err(status_to_anyhow)?;
    Ok(removed_text(name))
}

/// Remove the project `name` from the registry file.
pub fn remove_offline(registry_path: &Path, name: &str) -> Result<String> {
    let mut registry = Registry::load(registry_path)?;
    let before = registry.projects.len();
    registry.projects.retain(|p| p.name != name);
    if registry.projects.len() == before {
        bail!("Project '{name}' not found in registry");
    }
    registry.save(registry_path)?;
    Ok(removed_text(name))
}

fn removed_text(name: &str) -> String {
    format!("Removed project '{name}' from registry.\n")
}

/// `foundry registry edit <name>`, from its command-line arguments.
pub async fn edit_from_args(
    registry_path: &Path,
    addr: &str,
    offline: bool,
    name: &str,
    args: EditArgs,
) -> Result<()> {
    if offline {
        return edit(registry_path, addr, true, name, edits_from_args(args)?).await;
    }
    edit_online(addr, edit_request_from_args(name, &args)?).await
}

/// Apply `edits` to the project `name`.
pub async fn edit(
    registry_path: &Path,
    addr: &str,
    offline: bool,
    name: &str,
    edits: ProjectEdits,
) -> Result<()> {
    if offline {
        print!("{}", edit_offline(registry_path, name, edits)?);
        return Ok(());
    }
    edit_online(addr, edit_request(name, &edits)).await
}

async fn edit_online(addr: &str, request: RegistryEditRequest) -> Result<()> {
    let hint = registry_offline_hint(&format!("edit {}", request.name));
    let output = edit_with(&mut connect_daemon_required(addr, &hint).await?, request).await?;
    print!("{output}");
    Ok(())
}

/// Ask the daemon to edit a project.
pub async fn edit_with<T: DaemonTransport>(
    client: &mut FoundryClient<T>,
    request: RegistryEditRequest,
) -> Result<String> {
    let name = request.name.clone();
    client.registry_edit(request).await.map_err(status_to_anyhow)?;
    Ok(updated_text(&name))
}

/// Edit the project `name` in the registry file.
pub fn edit_offline(registry_path: &Path, name: &str, edits: ProjectEdits) -> Result<String> {
    let mut registry = Registry::load(registry_path)?;
    registry.edit_project(name, edits).map_err(|e| anyhow::anyhow!("{e}"))?;
    registry.save(registry_path)?;
    Ok(updated_text(name))
}

fn updated_text(name: &str) -> String {
    format!("Updated project '{name}'.\n")
}

/// Build a `RegistryAddRequest` from a parsed project spec.
fn add_request(spec: ProjectSpec) -> RegistryAddRequest {
    RegistryAddRequest {
        name: spec.name,
        path: spec.path,
        stack: spec.stack.to_string(),
        agent: spec.agent,
        repo: spec.repo,
        branch: spec.branch,
        iterate: spec.iterate,
        maintain: spec.maintain,
        push: spec.push,
        audit: spec.audit,
        release: spec.release,
        install_command: spec.install_command.unwrap_or_default(),
        install_brew: spec.install_brew.unwrap_or_default(),
        notes: spec.notes.unwrap_or_default(),
        timeout_secs: spec.timeout_secs.unwrap_or(0),
        update_policy: policy_wire(spec.update_policy),
        installs_skill: installs_skill_wire(spec.installs_skill.as_ref()),
    }
}

/// Build a `RegistryAddRequest` from command-line arguments. The daemon
/// judges the stack; a malformed policy or skill value is refused here.
pub fn add_request_from_args(args: SpecArgs) -> Result<RegistryAddRequest> {
    let update_policy = parse_update_policy(args.update_policy.as_deref())?;
    let installs_skill = parse_installs_skill_arg(args.installs_skill.as_deref())?;
    Ok(RegistryAddRequest {
        name: args.name,
        path: args.path,
        stack: args.stack,
        agent: args.agent,
        repo: args.repo,
        branch: args.branch,
        iterate: args.iterate,
        maintain: args.maintain,
        push: args.push,
        audit: args.audit,
        release: args.release,
        install_command: args.install_command.unwrap_or_default(),
        install_brew: args.install_brew.unwrap_or_default(),
        notes: args.notes.unwrap_or_default(),
        timeout_secs: args.timeout_secs.unwrap_or(0),
        update_policy: policy_wire(update_policy),
        installs_skill: installs_skill_wire(installs_skill.as_ref()),
    })
}

/// Build a `RegistryEditRequest` from a project name and its edit set.
fn edit_request(name: &str, edits: &ProjectEdits) -> RegistryEditRequest {
    let (skip_str, clear_skip) = match &edits.skip {
        None => (String::new(), false),
        Some(None) => (String::new(), true),
        Some(Some(reason)) => (reason.clone(), false),
    };
    let notes_str = edits.notes.as_deref().unwrap_or("").to_string();
    let clear_notes = edits.notes.as_deref().is_some_and(str::is_empty);
    RegistryEditRequest {
        name: name.to_string(),
        path: edits.path.clone().unwrap_or_default(),
        stack: edits.stack.as_ref().map_or_default(ToString::to_string),
        agent: edits.agent.clone().unwrap_or_default(),
        repo: edits.repo.clone().unwrap_or_default(),
        branch: edits.branch.clone().unwrap_or_default(),
        skip: skip_str,
        clear_skip,
        iterate: edits.iterate.unwrap_or(false),
        clear_iterate: edits.iterate.is_some_and(|v| !v),
        maintain: edits.maintain.unwrap_or(false),
        clear_maintain: edits.maintain.is_some_and(|v| !v),
        push: edits.push.unwrap_or(false),
        clear_push: edits.push.is_some_and(|v| !v),
        audit: edits.audit.unwrap_or(false),
        clear_audit: edits.audit.is_some_and(|v| !v),
        release: edits.release.unwrap_or(false),
        clear_release: edits.release.is_some_and(|v| !v),
        install_command: edits.install_command.clone().unwrap_or_default(),
        install_brew: edits.install_brew.clone().unwrap_or_default(),
        clear_install: edits.clear_install,
        notes: notes_str,
        clear_notes,
        timeout_secs: edits.timeout_secs.unwrap_or(0),
        clear_timeout: edits.clear_timeout,
        update_policy: policy_wire(edits.update_policy),
        installs_skill: installs_skill_wire(edits.installs_skill.as_ref()),
    }
}

/// Build a `RegistryEditRequest` from command-line arguments.
pub fn edit_request_from_args(name: &str, args: &EditArgs) -> Result<RegistryEditRequest> {
    let update_policy = parse_update_policy(args.update_policy.as_deref())?;
    let installs_skill = parse_installs_skill_arg(args.installs_skill.as_deref())?;
    let (skip_str, clear_skip) = match &args.skip {
        None => (String::new(), false),
        Some(skip) if skip.is_empty() => (String::new(), true),
        Some(skip) => (skip.clone(), false),
    };
    let notes_str = args.notes.as_deref().unwrap_or("").to_string();
    let clear_notes = args.notes.as_deref().is_some_and(str::is_empty);
    Ok(RegistryEditRequest {
        name: name.to_string(),
        path: args.path.clone().unwrap_or_default(),
        stack: args.stack.clone().unwrap_or_default(),
        agent: args.agent.clone().unwrap_or_default(),
        repo: args.repo.clone().unwrap_or_default(),
        branch: args.branch.clone().unwrap_or_default(),
        skip: skip_str,
        clear_skip,
        iterate: args.iterate.unwrap_or(false),
        clear_iterate: args.iterate.is_some_and(|value| !value),
        maintain: args.maintain.unwrap_or(false),
        clear_maintain: args.maintain.is_some_and(|value| !value),
        push: args.push.unwrap_or(false),
        clear_push: args.push.is_some_and(|value| !value),
        audit: args.audit.unwrap_or(false),
        clear_audit: args.audit.is_some_and(|value| !value),
        release: args.release.unwrap_or(false),
        clear_release: args.release.is_some_and(|value| !value),
        install_command: args.install_command.clone().unwrap_or_default(),
        install_brew: args.install_brew.clone().unwrap_or_default(),
        clear_install: args.clear_install,
        notes: notes_str,
        clear_notes,
        timeout_secs: args.timeout_secs.unwrap_or(0),
        clear_timeout: false,
        update_policy: policy_wire(update_policy),
        installs_skill: installs_skill_wire(installs_skill.as_ref()),
    })
}

/// Parse an optional `--update-policy` value, rejecting unknown names before
/// anything is sent to the daemon or written to disk.
fn parse_update_policy(value: Option<&str>) -> Result<Option<UpdatePolicy>> {
    value
        .map(str::parse::<UpdatePolicy>)
        .transpose()
        .map_err(|e| anyhow::anyhow!("{e}"))
}

/// The wire form of an optional policy: empty means "not set" / "unchanged".
fn policy_wire(policy: Option<UpdatePolicy>) -> String {
    policy.map_or_default(|p| p.to_string())
}

/// Parse an optional `--installs-skill` value, rejecting blank values before
/// anything is sent to the daemon or written to disk.
fn parse_installs_skill_arg(value: Option<&str>) -> Result<Option<InstallsSkill>> {
    value.map(parse_installs_skill).transpose().map_err(|e| anyhow::anyhow!("{e}"))
}

/// The wire form of an optional installs-skill value: empty means "not set" /
/// "unchanged", otherwise `true`, `false`, or the custom command.
fn installs_skill_wire(installs_skill: Option<&InstallsSkill>) -> String {
    match installs_skill {
        None => String::new(),
        Some(InstallsSkill::Default(enabled)) => enabled.to_string(),
        Some(InstallsSkill::Custom { command }) => command.clone(),
    }
}

/// Build a `ProjectSpec` from clap-parsed arguments.
pub fn spec_from_args(args: SpecArgs) -> Result<ProjectSpec> {
    let stack = parse_stack(&args.stack).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(ProjectSpec {
        name: args.name,
        path: args.path,
        stack,
        agent: args.agent,
        repo: args.repo,
        branch: args.branch,
        iterate: args.iterate,
        maintain: args.maintain,
        push: args.push,
        audit: args.audit,
        release: args.release,
        install_command: args.install_command,
        install_brew: args.install_brew,
        notes: args.notes,
        timeout_secs: args.timeout_secs,
        update_policy: parse_update_policy(args.update_policy.as_deref())?,
        installs_skill: parse_installs_skill_arg(args.installs_skill.as_deref())?,
    })
}

/// Build `ProjectEdits` from clap-parsed arguments.
pub fn edits_from_args(args: EditArgs) -> Result<ProjectEdits> {
    let stack = args
        .stack
        .as_deref()
        .map(parse_stack)
        .transpose()
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let skip = args.skip.map(|s| if s.is_empty() { None } else { Some(s) });
    Ok(ProjectEdits {
        path: args.path,
        stack,
        agent: args.agent,
        repo: args.repo,
        branch: args.branch,
        skip,
        iterate: args.iterate,
        maintain: args.maintain,
        push: args.push,
        audit: args.audit,
        release: args.release,
        install_command: args.install_command,
        install_brew: args.install_brew,
        clear_install: args.clear_install,
        notes: args.notes,
        timeout_secs: args.timeout_secs,
        update_policy: parse_update_policy(args.update_policy.as_deref())?,
        installs_skill: parse_installs_skill_arg(args.installs_skill.as_deref())?,
        ..Default::default()
    })
}

/// Load an existing registry or create a new empty one if the file doesn't exist.
fn load_or_init(path: &Path) -> Result<Registry> {
    if path.present() {
        Registry::load(path).map_err(Into::into)
    } else {
        Ok(Registry {
            version: 2,
            projects: vec![],
        })
    }
}

fn registry_offline_hint(command_suffix: &str) -> String {
    format!("foundry registry {command_suffix} --offline")
}

fn projects_text(entries: &[ProjectEntry], json: bool) -> Result<String> {
    if json {
        return Ok(render::registry::project_json(entries)?);
    }
    if entries.is_empty() {
        return Ok("No projects in registry.\n".to_string());
    }
    Ok(render::registry::project_table(entries))
}

fn project_from_proto(project: &Project) -> Result<ProjectEntry> {
    let stack = parse_stack(&project.stack).map_err(|e| anyhow::anyhow!("{e}"))?;
    let install = if !project.install_command.is_empty() {
        Some(InstallConfig::Command(project.install_command.clone()))
    } else if !project.install_brew.is_empty() {
        Some(InstallConfig::Brew(project.install_brew.clone()))
    } else {
        None
    };
    let installs_skill = if !project.installs_skill_command.is_empty() {
        Some(InstallsSkill::Custom {
            command: project.installs_skill_command.clone(),
        })
    } else if project.installs_skill_explicitly_disabled {
        Some(InstallsSkill::Default(false))
    } else if project.installs_skill_default {
        Some(InstallsSkill::Default(true))
    } else {
        None
    };

    Ok(ProjectEntry {
        name: project.name.clone(),
        path: project.path.clone(),
        stack,
        agent: project.agent.clone(),
        repo: project.repo.clone(),
        branch: project.branch.clone(),
        skip: if project.skip.is_empty() {
            None
        } else {
            Some(project.skip.clone())
        },
        actions: foundry_sdk::registry::ActionFlags {
            iterate: project.iterate,
            maintain: project.maintain,
            push: project.push,
            audit: project.audit,
            release: project.release,
        },
        install,
        installs_skill,
        notes: if project.notes.is_empty() {
            None
        } else {
            Some(project.notes.clone())
        },
        timeout_secs: if project.timeout_secs == 0 {
            None
        } else {
            Some(project.timeout_secs)
        },
        audit_exceptions: project.audit_exceptions.clone(),
        update_policy: parse_update_policy(
            Some(project.update_policy.as_str()).filter(|p| !p.is_empty()),
        )?,
    })
}

#[cfg(test)]
mod tests {
    use super::{EditArgs, SpecArgs, edit_request, edits_from_args, spec_from_args};
    use foundry_sdk::registry::{InstallsSkill, ProjectEdits};

    // --- spec_from_args ---

    #[test]
    fn spec_from_args_parses_valid_stack() {
        let spec = spec_from_args(SpecArgs {
            name: "proj".to_string(),
            path: "/tmp/proj".to_string(),
            stack: "rust".to_string(),
            agent: "claude".to_string(),
            repo: "o/proj".to_string(),
            branch: "main".to_string(),
            iterate: false,
            maintain: false,
            push: false,
            audit: false,
            release: false,
            install_command: None,
            install_brew: None,
            notes: None,
            timeout_secs: None,
            update_policy: None,
            installs_skill: None,
        })
        .expect("valid stack");
        assert_eq!(spec.stack.to_string(), "rust");
        assert_eq!(spec.name, "proj");
    }

    #[test]
    fn spec_from_args_returns_err_for_invalid_stack() {
        let result = spec_from_args(SpecArgs {
            name: "proj".to_string(),
            path: "/tmp/proj".to_string(),
            stack: "cobol".to_string(),
            agent: "claude".to_string(),
            repo: "o/proj".to_string(),
            branch: "main".to_string(),
            iterate: false,
            maintain: false,
            push: false,
            audit: false,
            release: false,
            install_command: None,
            install_brew: None,
            notes: None,
            timeout_secs: None,
            update_policy: None,
            installs_skill: None,
        });
        assert!(result.is_err());
    }

    // --- edits_from_args ---

    #[test]
    fn edits_from_args_skip_none_yields_none() {
        let edits = edits_from_args(EditArgs {
            path: None,
            stack: None,
            agent: None,
            repo: None,
            branch: None,
            skip: None,
            iterate: None,
            maintain: None,
            push: None,
            audit: None,
            release: None,
            install_command: None,
            install_brew: None,
            notes: None,
            timeout_secs: None,
            update_policy: None,
            installs_skill: None,
            clear_install: false,
        })
        .expect("ok");
        assert!(edits.skip.is_none());
    }

    #[test]
    fn edits_from_args_skip_empty_string_clears() {
        let edits = edits_from_args(EditArgs {
            path: None,
            stack: None,
            agent: None,
            repo: None,
            branch: None,
            skip: Some(String::new()),
            iterate: None,
            maintain: None,
            push: None,
            audit: None,
            release: None,
            install_command: None,
            install_brew: None,
            notes: None,
            timeout_secs: None,
            update_policy: None,
            installs_skill: None,
            clear_install: false,
        })
        .expect("ok");
        assert_eq!(edits.skip, Some(None));
    }

    #[test]
    fn edits_from_args_skip_reason_sets_value() {
        let edits = edits_from_args(EditArgs {
            path: None,
            stack: None,
            agent: None,
            repo: None,
            branch: None,
            skip: Some("reason".to_string()),
            iterate: None,
            maintain: None,
            push: None,
            audit: None,
            release: None,
            install_command: None,
            install_brew: None,
            notes: None,
            timeout_secs: None,
            update_policy: None,
            installs_skill: None,
            clear_install: false,
        })
        .expect("ok");
        assert_eq!(edits.skip, Some(Some("reason".to_string())));
    }

    #[test]
    fn edits_from_args_invalid_stack_returns_err() {
        let result = edits_from_args(EditArgs {
            path: None,
            stack: Some("cobol".to_string()),
            agent: None,
            repo: None,
            branch: None,
            skip: None,
            iterate: None,
            maintain: None,
            push: None,
            audit: None,
            release: None,
            install_command: None,
            install_brew: None,
            notes: None,
            timeout_secs: None,
            update_policy: None,
            installs_skill: None,
            clear_install: false,
        });
        assert!(result.is_err());
    }

    #[test]
    fn edits_from_args_valid_stack_parses() {
        let edits = edits_from_args(EditArgs {
            path: None,
            stack: Some("python".to_string()),
            agent: None,
            repo: None,
            branch: None,
            skip: None,
            iterate: None,
            maintain: None,
            push: None,
            audit: None,
            release: None,
            install_command: None,
            install_brew: None,
            notes: None,
            timeout_secs: None,
            update_policy: None,
            installs_skill: None,
            clear_install: false,
        })
        .expect("valid stack");
        assert!(edits.stack.is_some());
    }

    // --- edit_request ---

    #[test]
    fn edit_request_skip_none_yields_empty_and_no_clear() {
        let edits = ProjectEdits {
            skip: None,
            ..Default::default()
        };
        let req = edit_request("p", &edits);
        assert_eq!(req.skip, "");
        assert!(!req.clear_skip);
    }

    #[test]
    fn edit_request_skip_some_none_sets_clear() {
        let edits = ProjectEdits {
            skip: Some(None),
            ..Default::default()
        };
        let req = edit_request("p", &edits);
        assert_eq!(req.skip, "");
        assert!(req.clear_skip);
    }

    #[test]
    fn edit_request_skip_some_reason_sets_value() {
        let edits = ProjectEdits {
            skip: Some(Some("archived".to_string())),
            ..Default::default()
        };
        let req = edit_request("p", &edits);
        assert_eq!(req.skip, "archived");
        assert!(!req.clear_skip);
    }

    #[test]
    fn edit_request_iterate_false_sets_clear_iterate() {
        let edits = ProjectEdits {
            iterate: Some(false),
            ..Default::default()
        };
        let req = edit_request("p", &edits);
        assert!(!req.iterate);
        assert!(req.clear_iterate);
    }

    #[test]
    fn edit_request_iterate_true_sets_field_not_clear() {
        let edits = ProjectEdits {
            iterate: Some(true),
            ..Default::default()
        };
        let req = edit_request("p", &edits);
        assert!(req.iterate);
        assert!(!req.clear_iterate);
    }

    // --- update policy and clear-install ---

    fn bare_edit_args() -> EditArgs {
        EditArgs {
            path: None,
            stack: None,
            agent: None,
            repo: None,
            branch: None,
            skip: None,
            iterate: None,
            maintain: None,
            push: None,
            audit: None,
            release: None,
            install_command: None,
            install_brew: None,
            clear_install: false,
            notes: None,
            timeout_secs: None,
            update_policy: None,
            installs_skill: None,
        }
    }

    #[test]
    fn edit_request_from_args_carries_clear_install() {
        let req = super::edit_request_from_args(
            "proj",
            &EditArgs {
                clear_install: true,
                ..bare_edit_args()
            },
        )
        .unwrap();
        assert!(req.clear_install);
        assert_eq!(req.install_command, "");
    }

    #[test]
    fn edit_request_from_args_carries_update_policy() {
        let req = super::edit_request_from_args(
            "proj",
            &EditArgs {
                update_policy: Some("major".to_string()),
                ..bare_edit_args()
            },
        )
        .unwrap();
        assert_eq!(req.update_policy, "major");
        let unchanged = super::edit_request_from_args("proj", &bare_edit_args()).unwrap();
        assert_eq!(unchanged.update_policy, "");
    }

    #[test]
    fn edit_request_from_args_rejects_unknown_policy() {
        let err = super::edit_request_from_args(
            "proj",
            &EditArgs {
                update_policy: Some("latest".to_string()),
                ..bare_edit_args()
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("latest"), "{err}");
    }

    #[test]
    fn edits_from_args_offline_carries_clear_install_and_policy() {
        let edits = edits_from_args(EditArgs {
            clear_install: true,
            update_policy: Some("patch".to_string()),
            ..bare_edit_args()
        })
        .unwrap();
        assert!(edits.clear_install);
        assert_eq!(edits.update_policy, Some(foundry_sdk::registry::UpdatePolicy::Patch));
    }

    #[test]
    fn project_from_proto_reads_policy_and_treats_empty_as_unset() {
        let mut proto = crate::proto::Project {
            name: "p".to_string(),
            stack: "rust".to_string(),
            update_policy: "minor".to_string(),
            ..crate::proto::Project::default()
        };
        let entry = super::project_from_proto(&proto).unwrap();
        assert_eq!(entry.update_policy, Some(foundry_sdk::registry::UpdatePolicy::Minor));

        proto.update_policy = String::new();
        assert_eq!(super::project_from_proto(&proto).unwrap().update_policy, None);
    }

    // --- installs skill ---

    #[test]
    fn edit_request_from_args_carries_installs_skill() {
        let enable = super::edit_request_from_args(
            "proj",
            &EditArgs {
                installs_skill: Some("true".to_string()),
                ..bare_edit_args()
            },
        )
        .unwrap();
        assert_eq!(enable.installs_skill, "true");

        let custom = super::edit_request_from_args(
            "proj",
            &EditArgs {
                installs_skill: Some("hone init --global --force".to_string()),
                ..bare_edit_args()
            },
        )
        .unwrap();
        assert_eq!(custom.installs_skill, "hone init --global --force");

        let unchanged = super::edit_request_from_args("proj", &bare_edit_args()).unwrap();
        assert_eq!(unchanged.installs_skill, "");
    }

    #[test]
    fn edit_request_from_args_rejects_blank_installs_skill() {
        let err = super::edit_request_from_args(
            "proj",
            &EditArgs {
                installs_skill: Some("  ".to_string()),
                ..bare_edit_args()
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("installs-skill"), "{err}");
    }

    #[test]
    fn edits_from_args_offline_carries_installs_skill() {
        let edits = edits_from_args(EditArgs {
            installs_skill: Some("false".to_string()),
            ..bare_edit_args()
        })
        .unwrap();
        assert!(matches!(edits.installs_skill, Some(InstallsSkill::Default(false))));
    }

    #[test]
    fn edit_request_wires_installs_skill_from_edits() {
        let edits = ProjectEdits {
            installs_skill: Some(InstallsSkill::Default(false)),
            ..Default::default()
        };
        assert_eq!(edit_request("p", &edits).installs_skill, "false");
        assert_eq!(edit_request("p", &ProjectEdits::default()).installs_skill, "");
    }
}
