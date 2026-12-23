use std::path::Path;
use std::sync::{Arc, RwLock};

use tonic::{Request, Response, Status};

use foundry_sdk::registry::{
    InstallConfig, InstallsSkill, ProjectEdits, ProjectSpec, Registry, RegistryMutationError,
    UpdatePolicy, parse_installs_skill, parse_stack,
};

use crate::proto::{
    Project, RegistryAddRequest, RegistryAddResponse, RegistryEditRequest, RegistryEditResponse,
    RegistryListRequest, RegistryListResponse, RegistryRemoveRequest, RegistryRemoveResponse,
    RegistryShowRequest, RegistryShowResponse,
};

fn mutation_error_to_status(err: RegistryMutationError) -> Status {
    match err {
        RegistryMutationError::DuplicateName(name) => {
            Status::already_exists(format!("project '{name}' already exists"))
        }
        RegistryMutationError::NotFound(name) => {
            Status::not_found(format!("project '{name}' not found"))
        }
        RegistryMutationError::InvalidStack(s) => {
            Status::invalid_argument(format!("invalid stack '{s}'"))
        }
        RegistryMutationError::ConflictingInstall => {
            Status::invalid_argument("provide at most one of install_command or install_brew")
        }
        err @ (RegistryMutationError::InvalidUpdatePolicy(_)
        | RegistryMutationError::InvalidInstallsSkill) => Status::invalid_argument(err.to_string()),
    }
}

fn registry_persist_failed_status() -> Status {
    Status::internal("failed to persist registry state")
}

pub(super) fn project_to_proto(entry: &foundry_sdk::registry::ProjectEntry) -> Project {
    let (install_command, install_brew) = match &entry.install {
        Some(InstallConfig::Command(cmd)) => (cmd.clone(), String::new()),
        Some(InstallConfig::Brew(formula)) => (String::new(), formula.clone()),
        None => (String::new(), String::new()),
    };
    Project {
        name: entry.name.clone(),
        path: entry.path.clone(),
        stack: entry.stack.to_string(),
        agent: entry.agent.clone(),
        repo: entry.repo.clone(),
        branch: entry.branch.clone(),
        skip: entry.skip.clone().unwrap_or_default(),
        iterate: entry.actions.iterate,
        maintain: entry.actions.maintain,
        push: entry.actions.push,
        audit: entry.actions.audit,
        release: entry.actions.release,
        install_command,
        install_brew,
        notes: entry.notes.clone().unwrap_or_default(),
        timeout_secs: entry.timeout_secs.unwrap_or(0),
        installs_skill_default: matches!(entry.installs_skill, Some(InstallsSkill::Default(true))),
        installs_skill_explicitly_disabled: matches!(
            entry.installs_skill,
            Some(InstallsSkill::Default(false))
        ),
        installs_skill_command: match &entry.installs_skill {
            Some(InstallsSkill::Custom { command }) => command.clone(),
            _ => String::new(),
        },
        audit_exceptions: entry.audit_exceptions.clone(),
        update_policy: entry.update_policy.map(|p| p.to_string()).unwrap_or_default(),
    }
}

/// Parse an optional wire policy: empty means "not set" (add) or "unchanged" (edit).
fn policy_from_wire(value: &str) -> Result<Option<UpdatePolicy>, Status> {
    if value.is_empty() {
        return Ok(None);
    }
    value.parse::<UpdatePolicy>().map(Some).map_err(mutation_error_to_status)
}

pub(super) fn list(
    registry: &Arc<RwLock<Registry>>,
    _request: Request<RegistryListRequest>,
) -> Result<Response<RegistryListResponse>, Status> {
    let projects = registry
        .read()
        .map_err(|e| {
            tracing::error!(error = %e, "registry_list: registry lock poisoned");
            Status::internal("registry lock poisoned")
        })?
        .projects
        .iter()
        .map(project_to_proto)
        .collect();
    Ok(Response::new(RegistryListResponse { projects }))
}

pub(super) fn show(
    registry: &Arc<RwLock<Registry>>,
    request: Request<RegistryShowRequest>,
) -> Result<Response<RegistryShowResponse>, Status> {
    let req = request.into_inner();
    let project = registry
        .read()
        .map_err(|e| {
            tracing::error!(error = %e, "registry_show: registry lock poisoned");
            Status::internal("registry lock poisoned")
        })?
        .find_project(&req.name)
        .map(project_to_proto)
        .ok_or_else(|| Status::not_found(format!("project '{}' not found", req.name)))?;
    Ok(Response::new(RegistryShowResponse {
        project: Some(project),
    }))
}

pub(super) fn add(
    registry: &Arc<RwLock<Registry>>,
    registry_path: &Path,
    request: Request<RegistryAddRequest>,
) -> Result<Response<RegistryAddResponse>, Status> {
    let req = request.into_inner();

    let stack = parse_stack(if req.stack.is_empty() {
        "rust"
    } else {
        &req.stack
    })
    .map_err(mutation_error_to_status)?;

    let branch = if req.branch.is_empty() {
        "main".to_string()
    } else {
        req.branch.clone()
    };

    // Validate mutual exclusivity client-side before calling add_project.
    if !req.install_command.is_empty() && !req.install_brew.is_empty() {
        return Err(mutation_error_to_status(RegistryMutationError::ConflictingInstall));
    }

    let spec = ProjectSpec {
        name: req.name.clone(),
        path: req.path.clone(),
        stack,
        agent: req.agent.clone(),
        repo: req.repo.clone(),
        branch,
        iterate: req.iterate,
        maintain: req.maintain,
        push: req.push,
        audit: req.audit,
        release: req.release,
        install_command: if req.install_command.is_empty() {
            None
        } else {
            Some(req.install_command.clone())
        },
        install_brew: if req.install_brew.is_empty() {
            None
        } else {
            Some(req.install_brew.clone())
        },
        notes: if req.notes.is_empty() {
            None
        } else {
            Some(req.notes.clone())
        },
        timeout_secs: if req.timeout_secs == 0 {
            None
        } else {
            Some(req.timeout_secs)
        },
        update_policy: policy_from_wire(&req.update_policy)?,
        installs_skill: installs_skill_from_wire(&req.installs_skill)?,
    };

    let entry_proto = {
        let mut reg = registry.write().map_err(|e| {
            tracing::error!(error = %e, "registry_add: registry lock poisoned");
            Status::internal("registry lock poisoned")
        })?;
        let mut updated = reg.clone();
        let entry = updated.add_project(spec).map_err(mutation_error_to_status)?;
        let proto = project_to_proto(entry);
        updated.save(registry_path).map_err(|e| {
            tracing::error!(error = %e, "registry_add: failed to persist registry state");
            registry_persist_failed_status()
        })?;
        *reg = updated;
        proto
    };

    tracing::info!(project = %req.name, "registry_add: project added");

    Ok(Response::new(RegistryAddResponse {
        project: Some(entry_proto),
    }))
}

pub(super) fn remove(
    registry: &Arc<RwLock<Registry>>,
    registry_path: &Path,
    request: Request<RegistryRemoveRequest>,
) -> Result<Response<RegistryRemoveResponse>, Status> {
    let req = request.into_inner();

    {
        let mut reg = registry.write().map_err(|e| {
            tracing::error!(error = %e, "registry_remove: registry lock poisoned");
            Status::internal("registry lock poisoned")
        })?;
        let mut updated = reg.clone();
        updated.remove_project(&req.name).map_err(mutation_error_to_status)?;
        updated.save(registry_path).map_err(|e| {
            tracing::error!(error = %e, "registry_remove: failed to persist registry state");
            registry_persist_failed_status()
        })?;
        *reg = updated;
    }

    tracing::info!(project = %req.name, "registry_remove: project removed");

    Ok(Response::new(RegistryRemoveResponse {}))
}

/// Maps every proto field to its domain counterpart, validates mutual exclusivity, and
/// constructs the `ProjectEdits` struct used by the registry's `edit_project` method.
fn edits_from_request(req: &RegistryEditRequest) -> Result<ProjectEdits, Status> {
    let stack = if req.stack.is_empty() {
        None
    } else {
        Some(parse_stack(&req.stack).map_err(mutation_error_to_status)?)
    };

    // Validate mutual exclusivity before building edits.
    if !req.install_command.is_empty() && !req.install_brew.is_empty() {
        return Err(mutation_error_to_status(RegistryMutationError::ConflictingInstall));
    }

    let skip = if req.clear_skip {
        Some(None)
    } else if req.skip.is_empty() {
        None
    } else {
        Some(Some(req.skip.clone()))
    };

    Ok(ProjectEdits {
        path: if req.path.is_empty() {
            None
        } else {
            Some(req.path.clone())
        },
        stack,
        agent: if req.agent.is_empty() {
            None
        } else {
            Some(req.agent.clone())
        },
        repo: if req.repo.is_empty() {
            None
        } else {
            Some(req.repo.clone())
        },
        branch: if req.branch.is_empty() {
            None
        } else {
            Some(req.branch.clone())
        },
        skip,
        iterate: if req.clear_iterate {
            Some(false)
        } else if req.iterate {
            Some(true)
        } else {
            None
        },
        maintain: if req.clear_maintain {
            Some(false)
        } else if req.maintain {
            Some(true)
        } else {
            None
        },
        push: if req.clear_push {
            Some(false)
        } else if req.push {
            Some(true)
        } else {
            None
        },
        audit: if req.clear_audit {
            Some(false)
        } else if req.audit {
            Some(true)
        } else {
            None
        },
        release: if req.clear_release {
            Some(false)
        } else if req.release {
            Some(true)
        } else {
            None
        },
        install_command: if req.install_command.is_empty() {
            None
        } else {
            Some(req.install_command.clone())
        },
        install_brew: if req.install_brew.is_empty() {
            None
        } else {
            Some(req.install_brew.clone())
        },
        clear_install: req.clear_install,
        // notes: empty string → clear (edit_project treats "" as "unset")
        notes: if req.clear_notes {
            Some(String::new())
        } else if req.notes.is_empty() {
            None
        } else {
            Some(req.notes.clone())
        },
        timeout_secs: if req.timeout_secs == 0 {
            None
        } else {
            Some(req.timeout_secs)
        },
        clear_timeout: req.clear_timeout,
        update_policy: policy_from_wire(&req.update_policy)?,
        installs_skill: installs_skill_from_wire(&req.installs_skill)?,
    })
}

/// Parse the wire installs-skill value: empty means "not set" / "unchanged".
fn installs_skill_from_wire(value: &str) -> Result<Option<InstallsSkill>, Status> {
    if value.is_empty() {
        return Ok(None);
    }
    parse_installs_skill(value).map(Some).map_err(mutation_error_to_status)
}

pub(super) fn edit(
    registry: &Arc<RwLock<Registry>>,
    registry_path: &Path,
    request: Request<RegistryEditRequest>,
) -> Result<Response<RegistryEditResponse>, Status> {
    let req = request.into_inner();
    let edits = edits_from_request(&req)?;

    let entry_proto = {
        let mut reg = registry.write().map_err(|e| {
            tracing::error!(error = %e, "registry_edit: registry lock poisoned");
            Status::internal("registry lock poisoned")
        })?;
        let mut updated = reg.clone();
        let entry = updated.edit_project(&req.name, edits).map_err(mutation_error_to_status)?;
        let proto = project_to_proto(entry);
        updated.save(registry_path).map_err(|e| {
            tracing::error!(error = %e, "registry_edit: failed to persist registry state");
            registry_persist_failed_status()
        })?;
        *reg = updated;
        proto
    };

    tracing::info!(project = %req.name, "registry_edit: project updated");

    Ok(Response::new(RegistryEditResponse {
        project: Some(entry_proto),
    }))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, RwLock};

    use tonic::Request;

    use foundry_sdk::registry::{
        ActionFlags, InstallConfig, InstallsSkill, ProjectEntry, Registry, RegistryMutationError,
        Stack,
    };

    use crate::proto::{
        RegistryAddRequest, RegistryEditRequest, RegistryListRequest, RegistryRemoveRequest,
        RegistryShowRequest,
    };

    use super::{
        add, edit, edits_from_request, list, mutation_error_to_status, project_to_proto, remove,
        show,
    };

    fn empty_registry() -> Arc<RwLock<Registry>> {
        Arc::new(RwLock::new(Registry {
            version: 2,
            projects: vec![],
        }))
    }

    fn add_request(name: &str) -> Request<RegistryAddRequest> {
        Request::new(RegistryAddRequest {
            name: name.to_string(),
            path: format!("/tmp/{name}"),
            stack: "rust".to_string(),
            agent: "claude".to_string(),
            repo: format!("owner/{name}"),
            branch: "main".to_string(),
            iterate: true,
            maintain: false,
            push: false,
            audit: false,
            release: false,
            install_command: String::new(),
            install_brew: String::new(),
            notes: String::new(),
            timeout_secs: 0,
            update_policy: String::new(),
            installs_skill: String::new(),
        })
    }

    fn tmp_path() -> (foundry_sdk::test_support::MemoryFile, std::path::PathBuf) {
        let f = foundry_sdk::test_support::MemoryFile::new();
        let p = f.path().to_path_buf();
        (f, p)
    }

    #[test]
    fn mutation_error_already_exists_maps_to_already_exists_code() {
        let s = mutation_error_to_status(RegistryMutationError::DuplicateName("p".to_string()));
        assert_eq!(s.code(), tonic::Code::AlreadyExists);
        assert!(s.message().contains('p'));
    }

    #[test]
    fn mutation_error_not_found_maps_to_not_found_code() {
        let s = mutation_error_to_status(RegistryMutationError::NotFound("q".to_string()));
        assert_eq!(s.code(), tonic::Code::NotFound);
    }

    #[test]
    fn mutation_error_invalid_stack_maps_to_invalid_argument() {
        let s = mutation_error_to_status(RegistryMutationError::InvalidStack("bad".to_string()));
        assert_eq!(s.code(), tonic::Code::InvalidArgument);
    }

    #[test]
    fn mutation_error_conflicting_install_maps_to_invalid_argument() {
        let s = mutation_error_to_status(RegistryMutationError::ConflictingInstall);
        assert_eq!(s.code(), tonic::Code::InvalidArgument);
    }

    #[test]
    fn project_to_proto_no_install_defaults_to_empty_strings() {
        let entry = ProjectEntry {
            name: "alpha".to_string(),
            path: "/tmp/alpha".to_string(),
            stack: Stack::Rust,
            agent: "claude".to_string(),
            repo: "owner/alpha".to_string(),
            branch: "main".to_string(),
            skip: None,
            actions: ActionFlags::default(),
            install: None,
            installs_skill: None,
            notes: None,
            timeout_secs: None,
            audit_exceptions: Vec::new(),
            update_policy: None,
        };
        let proto = project_to_proto(&entry);
        assert_eq!(proto.install_command, "");
        assert_eq!(proto.install_brew, "");
        assert_eq!(proto.skip, "");
        assert_eq!(proto.notes, "");
        assert_eq!(proto.timeout_secs, 0);
        assert!(!proto.installs_skill_default);
        assert!(!proto.installs_skill_explicitly_disabled);
        assert_eq!(proto.installs_skill_command, "");
        assert!(
            proto.audit_exceptions.is_empty(),
            "expected `proto.audit_exceptions` to be empty: {:?}",
            proto.audit_exceptions
        );
    }

    #[test]
    fn project_to_proto_command_install_splits_correctly() {
        let entry = ProjectEntry {
            name: "beta".to_string(),
            path: "/tmp/beta".to_string(),
            stack: Stack::Rust,
            agent: "claude".to_string(),
            repo: String::new(),
            branch: "main".to_string(),
            skip: None,
            actions: ActionFlags::default(),
            install: Some(InstallConfig::Command("./install.sh".to_string())),
            installs_skill: None,
            notes: Some("a note".to_string()),
            timeout_secs: Some(120),
            audit_exceptions: Vec::new(),
            update_policy: None,
        };
        let proto = project_to_proto(&entry);
        assert_eq!(proto.install_command, "./install.sh");
        assert_eq!(proto.install_brew, "");
        assert_eq!(proto.notes, "a note");
        assert_eq!(proto.timeout_secs, 120);
    }

    #[test]
    fn project_to_proto_brew_install_splits_correctly() {
        let entry = ProjectEntry {
            name: "gamma".to_string(),
            path: "/tmp/gamma".to_string(),
            stack: Stack::Rust,
            agent: "claude".to_string(),
            repo: String::new(),
            branch: "main".to_string(),
            skip: None,
            actions: ActionFlags::default(),
            install: Some(InstallConfig::Brew("svetzal/tap/foundry".to_string())),
            installs_skill: None,
            notes: None,
            timeout_secs: None,
            audit_exceptions: Vec::new(),
            update_policy: None,
        };
        let proto = project_to_proto(&entry);
        assert_eq!(proto.install_command, "");
        assert_eq!(proto.install_brew, "svetzal/tap/foundry");
    }

    #[test]
    fn project_to_proto_preserves_installs_skill_and_audit_exceptions() {
        let entry = ProjectEntry {
            name: "delta".to_string(),
            path: "/tmp/delta".to_string(),
            stack: Stack::Rust,
            agent: "claude".to_string(),
            repo: "owner/delta".to_string(),
            branch: "main".to_string(),
            skip: None,
            actions: ActionFlags::default(),
            install: None,
            installs_skill: Some(InstallsSkill::Custom {
                command: "foundry init --global --force".to_string(),
            }),
            notes: None,
            timeout_secs: None,
            audit_exceptions: vec!["RUSTSEC-2026-0001".to_string()],
            update_policy: None,
        };

        let proto = project_to_proto(&entry);

        assert_eq!(proto.installs_skill_command, "foundry init --global --force");
        assert!(!proto.installs_skill_default);
        assert!(!proto.installs_skill_explicitly_disabled);
        assert_eq!(proto.audit_exceptions, vec!["RUSTSEC-2026-0001"]);
    }

    #[test]
    fn list_returns_all_projects_from_registry_state() {
        let registry = Arc::new(RwLock::new(Registry {
            version: 2,
            projects: vec![
                ProjectEntry {
                    name: "alpha".to_string(),
                    path: "/tmp/alpha".to_string(),
                    stack: Stack::Rust,
                    agent: "claude".to_string(),
                    repo: "owner/alpha".to_string(),
                    branch: "main".to_string(),
                    skip: None,
                    actions: ActionFlags::default(),
                    install: None,
                    installs_skill: None,
                    notes: Some("daemon-owned".to_string()),
                    timeout_secs: None,
                    audit_exceptions: vec![],
                    update_policy: None,
                },
                ProjectEntry {
                    name: "beta".to_string(),
                    path: "/tmp/beta".to_string(),
                    stack: Stack::Python,
                    agent: "codex".to_string(),
                    repo: "owner/beta".to_string(),
                    branch: "develop".to_string(),
                    skip: Some("hold".to_string()),
                    actions: ActionFlags::default(),
                    install: None,
                    installs_skill: Some(InstallsSkill::Default(false)),
                    notes: None,
                    timeout_secs: None,
                    audit_exceptions: vec![],
                    update_policy: None,
                },
            ],
        }));

        let response = list(&registry, Request::new(RegistryListRequest {})).unwrap().into_inner();

        assert_eq!(response.projects.len(), 2);
        assert_eq!(response.projects[0].name, "alpha");
        assert_eq!(response.projects[0].notes, "daemon-owned");
        assert_eq!(response.projects[1].name, "beta");
        assert_eq!(response.projects[1].skip, "hold");
        assert!(response.projects[1].installs_skill_explicitly_disabled);
    }

    #[test]
    fn show_returns_exact_name_match() {
        let registry = Arc::new(RwLock::new(Registry {
            version: 2,
            projects: vec![ProjectEntry {
                name: "alpha".to_string(),
                path: "/tmp/alpha".to_string(),
                stack: Stack::Rust,
                agent: "claude".to_string(),
                repo: "owner/alpha".to_string(),
                branch: "main".to_string(),
                skip: None,
                actions: ActionFlags::default(),
                install: None,
                installs_skill: Some(InstallsSkill::Default(true)),
                notes: Some("server only".to_string()),
                timeout_secs: None,
                audit_exceptions: vec!["RUSTSEC-2026-0002".to_string()],
                update_policy: None,
            }],
        }));

        let response = show(
            &registry,
            Request::new(RegistryShowRequest {
                name: "alpha".to_string(),
            }),
        )
        .expect("show should succeed")
        .into_inner();
        let project = response.project.expect("project payload");

        assert_eq!(project.name, "alpha");
        assert_eq!(project.path, "/tmp/alpha");
        assert_eq!(project.repo, "owner/alpha");
        assert_eq!(project.notes, "server only");
        assert!(project.installs_skill_default);
        assert_eq!(project.audit_exceptions, vec!["RUSTSEC-2026-0002"]);
    }

    #[test]
    fn show_missing_project_returns_not_found() {
        let registry = empty_registry();

        let err = show(
            &registry,
            Request::new(RegistryShowRequest {
                name: "ghost".to_string(),
            }),
        )
        .expect_err("missing project should fail");

        assert_eq!(err.code(), tonic::Code::NotFound);
        assert_eq!(err.message(), "project 'ghost' not found");
    }

    #[test]
    fn add_inserts_project_and_returns_proto() {
        let reg = empty_registry();
        let (_f, path) = tmp_path();

        let resp = add(&reg, &path, add_request("proj-a")).expect("add should succeed");
        let proto = resp.into_inner().project.unwrap();

        assert_eq!(proto.name, "proj-a");
        assert!(proto.iterate);
        assert_eq!(reg.read().unwrap().projects.len(), 1);
    }

    #[test]
    fn add_with_conflicting_install_returns_invalid_argument() {
        let reg = empty_registry();
        let (_f, path) = tmp_path();
        let req = Request::new(RegistryAddRequest {
            name: "x".to_string(),
            path: "/tmp/x".to_string(),
            stack: "rust".to_string(),
            agent: String::new(),
            repo: String::new(),
            branch: "main".to_string(),
            iterate: false,
            maintain: false,
            push: false,
            audit: false,
            release: false,
            install_command: "cmd".to_string(),
            install_brew: "brew".to_string(),
            notes: String::new(),
            timeout_secs: 0,
            update_policy: String::new(),
            installs_skill: String::new(),
        });
        let err = add(&reg, &path, req).unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }

    #[test]
    fn remove_deletes_project() {
        let reg = empty_registry();
        let (_f, path) = tmp_path();
        add(&reg, &path, add_request("to-rm")).unwrap();
        remove(
            &reg,
            &path,
            Request::new(RegistryRemoveRequest {
                name: "to-rm".to_string(),
            }),
        )
        .unwrap();
        assert!(reg.read().unwrap().projects.is_empty());
    }

    #[test]
    fn remove_unknown_project_returns_not_found() {
        let reg = empty_registry();
        let (_f, path) = tmp_path();
        let err = remove(
            &reg,
            &path,
            Request::new(RegistryRemoveRequest {
                name: "ghost".to_string(),
            }),
        )
        .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[test]
    fn edit_updates_agent_field() {
        let reg = empty_registry();
        let (_f, path) = tmp_path();
        add(&reg, &path, add_request("editable")).unwrap();

        let resp = edit(
            &reg,
            &path,
            Request::new(RegistryEditRequest {
                name: "editable".to_string(),
                path: String::new(),
                stack: String::new(),
                agent: "gemini".to_string(),
                repo: String::new(),
                branch: String::new(),
                skip: String::new(),
                clear_skip: false,
                iterate: false,
                clear_iterate: false,
                maintain: false,
                clear_maintain: false,
                push: false,
                clear_push: false,
                audit: false,
                clear_audit: false,
                release: false,
                clear_release: false,
                install_command: String::new(),
                install_brew: String::new(),
                clear_install: false,
                notes: String::new(),
                clear_notes: false,
                timeout_secs: 0,
                clear_timeout: false,
                update_policy: String::new(),
                installs_skill: String::new(),
            }),
        )
        .unwrap();

        let proto = resp.into_inner().project.unwrap();
        assert_eq!(proto.agent, "gemini");
    }

    #[test]
    fn edit_unknown_project_returns_not_found() {
        let reg = empty_registry();
        let (_f, path) = tmp_path();
        let err = edit(
            &reg,
            &path,
            Request::new(RegistryEditRequest {
                name: "ghost".to_string(),
                path: String::new(),
                stack: String::new(),
                agent: String::new(),
                repo: String::new(),
                branch: String::new(),
                skip: String::new(),
                clear_skip: false,
                iterate: false,
                clear_iterate: false,
                maintain: false,
                clear_maintain: false,
                push: false,
                clear_push: false,
                audit: false,
                clear_audit: false,
                release: false,
                clear_release: false,
                install_command: String::new(),
                install_brew: String::new(),
                clear_install: false,
                notes: String::new(),
                clear_notes: false,
                timeout_secs: 0,
                clear_timeout: false,
                update_policy: String::new(),
                installs_skill: String::new(),
            }),
        )
        .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[test]
    fn edits_from_request_conflicting_install_returns_invalid_argument() {
        let req = RegistryEditRequest {
            name: "x".to_string(),
            path: String::new(),
            stack: String::new(),
            agent: String::new(),
            repo: String::new(),
            branch: String::new(),
            skip: String::new(),
            clear_skip: false,
            iterate: false,
            clear_iterate: false,
            maintain: false,
            clear_maintain: false,
            push: false,
            clear_push: false,
            audit: false,
            clear_audit: false,
            release: false,
            clear_release: false,
            install_command: "cmd".to_string(),
            install_brew: "brew".to_string(),
            clear_install: false,
            notes: String::new(),
            clear_notes: false,
            timeout_secs: 0,
            clear_timeout: false,
            update_policy: String::new(),
            installs_skill: String::new(),
        };
        let err = edits_from_request(&req).unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }

    #[test]
    fn edits_from_request_tri_state_flags_iterate() {
        // iterate=true, clear_iterate=false → Some(true)
        let mut req = RegistryEditRequest {
            name: "x".to_string(),
            path: String::new(),
            stack: String::new(),
            agent: String::new(),
            repo: String::new(),
            branch: String::new(),
            skip: String::new(),
            clear_skip: false,
            iterate: true,
            clear_iterate: false,
            maintain: false,
            clear_maintain: false,
            push: false,
            clear_push: false,
            audit: false,
            clear_audit: false,
            release: false,
            clear_release: false,
            install_command: String::new(),
            install_brew: String::new(),
            clear_install: false,
            notes: String::new(),
            clear_notes: false,
            timeout_secs: 0,
            clear_timeout: false,
            update_policy: String::new(),
            installs_skill: String::new(),
        };
        let edits = edits_from_request(&req).unwrap();
        assert_eq!(edits.iterate, Some(true));

        // clear_iterate=true → Some(false), regardless of iterate flag
        req.iterate = false;
        req.clear_iterate = true;
        let edits = edits_from_request(&req).unwrap();
        assert_eq!(edits.iterate, Some(false));

        // both false → None (no change)
        req.clear_iterate = false;
        let edits = edits_from_request(&req).unwrap();
        assert_eq!(edits.iterate, None);
    }

    // --- update policy ---

    fn policy_edit_request(name: &str, policy: &str) -> Request<RegistryEditRequest> {
        Request::new(RegistryEditRequest {
            name: name.to_string(),
            update_policy: policy.to_string(),
            ..RegistryEditRequest::default()
        })
    }

    #[test]
    fn add_records_update_policy_and_reports_it() {
        let reg = empty_registry();
        let (_f, path) = tmp_path();
        let mut req = add_request("proj-p").into_inner();
        req.update_policy = "patch".to_string();

        let proto = add(&reg, &path, Request::new(req)).unwrap().into_inner().project.unwrap();

        assert_eq!(proto.update_policy, "patch");
        assert_eq!(
            reg.read().unwrap().projects[0].update_policy,
            Some(foundry_sdk::registry::UpdatePolicy::Patch)
        );
    }

    #[test]
    fn add_without_policy_leaves_it_unset() {
        let reg = empty_registry();
        let (_f, path) = tmp_path();
        let proto = add(&reg, &path, add_request("proj-u")).unwrap().into_inner().project.unwrap();
        assert_eq!(proto.update_policy, "");
        assert_eq!(reg.read().unwrap().projects[0].update_policy, None);
    }

    #[test]
    fn add_with_unknown_policy_is_invalid_argument_and_changes_nothing() {
        let reg = empty_registry();
        let (_f, path) = tmp_path();
        let mut req = add_request("proj-x").into_inner();
        req.update_policy = "latest".to_string();

        let err = add(&reg, &path, Request::new(req)).unwrap_err();

        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(err.message().contains("latest"), "{}", err.message());
        assert!(reg.read().unwrap().projects.is_empty());
    }

    #[test]
    fn edit_sets_update_policy_and_empty_leaves_it_unchanged() {
        let reg = empty_registry();
        let (_f, path) = tmp_path();
        add(&reg, &path, add_request("proj-e")).unwrap();

        let proto = edit(&reg, &path, policy_edit_request("proj-e", "major"))
            .unwrap()
            .into_inner()
            .project
            .unwrap();
        assert_eq!(proto.update_policy, "major");

        let proto = edit(&reg, &path, policy_edit_request("proj-e", ""))
            .unwrap()
            .into_inner()
            .project
            .unwrap();
        assert_eq!(proto.update_policy, "major");
    }

    #[test]
    fn edit_clear_install_removes_the_install_config() {
        let reg = empty_registry();
        let (_f, path) = tmp_path();
        let mut req = add_request("proj-i").into_inner();
        req.install_command = "./install.sh".to_string();
        add(&reg, &path, Request::new(req)).unwrap();

        let proto = edit(
            &reg,
            &path,
            Request::new(RegistryEditRequest {
                name: "proj-i".to_string(),
                clear_install: true,
                ..RegistryEditRequest::default()
            }),
        )
        .unwrap()
        .into_inner()
        .project
        .unwrap();

        assert_eq!(proto.install_command, "");
        assert!(reg.read().unwrap().projects[0].install.is_none());
    }

    // --- installs skill ---

    fn installs_skill_edit_request(name: &str, value: &str) -> Request<RegistryEditRequest> {
        Request::new(RegistryEditRequest {
            name: name.to_string(),
            installs_skill: value.to_string(),
            ..RegistryEditRequest::default()
        })
    }

    #[test]
    fn add_records_installs_skill_and_reports_it() {
        let reg = empty_registry();
        let (_f, path) = tmp_path();
        let mut req = add_request("proj-s").into_inner();
        req.installs_skill = "true".to_string();

        let proto = add(&reg, &path, Request::new(req)).unwrap().into_inner().project.unwrap();

        assert!(proto.installs_skill_default);
        assert!(matches!(
            reg.read().unwrap().projects[0].installs_skill,
            Some(InstallsSkill::Default(true))
        ));
    }

    #[test]
    fn edit_sets_installs_skill_and_empty_leaves_it_unchanged() {
        let reg = empty_registry();
        let (_f, path) = tmp_path();
        add(&reg, &path, add_request("proj-k")).unwrap();

        let proto =
            edit(&reg, &path, installs_skill_edit_request("proj-k", "hone init --global --force"))
                .unwrap()
                .into_inner()
                .project
                .unwrap();
        assert_eq!(proto.installs_skill_command, "hone init --global --force");

        let proto = edit(&reg, &path, installs_skill_edit_request("proj-k", "false"))
            .unwrap()
            .into_inner()
            .project
            .unwrap();
        assert!(proto.installs_skill_explicitly_disabled);
        assert_eq!(proto.installs_skill_command, "");

        let proto = edit(&reg, &path, installs_skill_edit_request("proj-k", ""))
            .unwrap()
            .into_inner()
            .project
            .unwrap();
        assert!(proto.installs_skill_explicitly_disabled);
    }

    #[test]
    fn edit_with_blank_installs_skill_is_invalid_argument_and_changes_nothing() {
        let reg = empty_registry();
        let (_f, path) = tmp_path();
        add(&reg, &path, add_request("proj-b")).unwrap();

        let err = edit(&reg, &path, installs_skill_edit_request("proj-b", "   ")).unwrap_err();

        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(reg.read().unwrap().projects[0].installs_skill.is_none());
    }

    #[test]
    fn add_with_blank_installs_skill_is_invalid_argument_and_changes_nothing() {
        let reg = empty_registry();
        let (_f, path) = tmp_path();
        let mut req = add_request("proj-w").into_inner();
        req.installs_skill = " ".to_string();

        let err = add(&reg, &path, Request::new(req)).unwrap_err();

        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(reg.read().unwrap().projects.is_empty());
    }
}
