//! The `foundry registry` commands against the real service, in process.
//! `src/dispatch_tests.rs` covers how command-line arguments reach them.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use foundry_cli::registry_commands::{
    self, EditArgs, SpecArgs, add_request_from_args, add_with, edit_request_from_args, edit_with,
    init_offline, list_offline, list_with, remove_offline, remove_with, show_offline, show_with,
};
use foundry_sdk::registry::{
    ActionFlags, InstallConfig, ProjectEdits, ProjectEntry, ProjectSpec, Registry, Stack,
};
use foundry_sdk::sentinel::SentinelStore;
use foundry_sdk::test_support::MemoryFile;
use support::{Daemon, NO_DAEMON, assert_unreachable_leaves_the_client_file_alone};

/// An empty but valid registry file: the offline path loads the file when it
/// exists, so it must hold valid JSON.
fn init_registry() -> MemoryFile {
    let file = MemoryFile::new();
    registry_of(vec![]).save(file.path()).expect("save initial empty registry");
    file
}

fn registry_of(projects: Vec<ProjectEntry>) -> Registry {
    Registry {
        version: 2,
        projects,
    }
}

fn daemon(projects: Vec<ProjectEntry>) -> Daemon {
    Daemon::new(registry_of(projects), SentinelStore::default_seed())
}

fn daemon_project(name: &str) -> ProjectEntry {
    ProjectEntry {
        name: name.to_string(),
        path: format!("/srv/{name}"),
        stack: Stack::Rust,
        agent: "claude".to_string(),
        repo: format!("daemon/{name}"),
        branch: "main".to_string(),
        skip: None,
        actions: ActionFlags::default(),
        install: None,
        installs_skill: None,
        notes: Some(format!("notes from daemon for {name}")),
        timeout_secs: Some(42),
        audit_exceptions: vec![],
        update_policy: None,
    }
}

fn daemon_project_with_actions(name: &str) -> ProjectEntry {
    ProjectEntry {
        actions: ActionFlags {
            iterate: true,
            maintain: true,
            push: false,
            audit: true,
            release: false,
        },
        ..daemon_project(name)
    }
}

fn fully_populated_project(name: &str) -> ProjectEntry {
    ProjectEntry {
        name: name.to_string(),
        path: format!("/srv/{name}"),
        stack: Stack::Rust,
        agent: "codex".to_string(),
        repo: format!("daemon/{name}"),
        branch: "release".to_string(),
        skip: Some("Paused for rollout".to_string()),
        actions: ActionFlags {
            iterate: true,
            maintain: true,
            push: true,
            audit: false,
            release: true,
        },
        install: Some(InstallConfig::Command("./install.sh".to_string())),
        installs_skill: None,
        notes: Some(format!("daemon note for {name}")),
        timeout_secs: Some(75),
        audit_exceptions: vec![],
        update_policy: None,
    }
}

fn online_added_project() -> ProjectEntry {
    ProjectEntry {
        name: "alpha".to_string(),
        path: "/srv/alpha".to_string(),
        stack: Stack::Rust,
        agent: "codex".to_string(),
        repo: "daemon/alpha".to_string(),
        branch: "release".to_string(),
        skip: None,
        actions: ActionFlags {
            iterate: true,
            maintain: true,
            push: true,
            audit: true,
            release: true,
        },
        install: Some(InstallConfig::Command("./install.sh".to_string())),
        installs_skill: None,
        notes: Some("daemon-owned add".to_string()),
        timeout_secs: Some(75),
        audit_exceptions: vec![],
        update_policy: None,
    }
}

fn online_edited_project() -> ProjectEntry {
    ProjectEntry {
        skip: Some("Waiting for deploy".to_string()),
        install: Some(InstallConfig::Brew("foundry".to_string())),
        notes: Some("daemon-owned edit".to_string()),
        timeout_secs: Some(90),
        actions: ActionFlags {
            iterate: true,
            maintain: true,
            push: false,
            audit: true,
            release: false,
        },
        path: "/srv/alpha-edited".to_string(),
        repo: "daemon/alpha-edited".to_string(),
        ..online_added_project()
    }
}

fn simple_spec(name: &str, path: &str, stack: Stack) -> ProjectSpec {
    ProjectSpec {
        name: name.to_string(),
        path: path.to_string(),
        stack,
        agent: "claude".to_string(),
        repo: format!("o/{name}"),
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
    }
}

/// `foundry registry add` with only its required arguments.
fn add_args(name: &str, stack: &str) -> SpecArgs {
    SpecArgs {
        name: name.to_string(),
        path: format!("/srv/{name}"),
        stack: stack.to_string(),
        agent: "claude".to_string(),
        repo: format!("daemon/{name}"),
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
    }
}

/// `foundry registry edit` with no flag given.
fn edit_args() -> EditArgs {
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

async fn add_online(daemon: &mut Daemon, args: SpecArgs) -> anyhow::Result<String> {
    add_with(&mut daemon.client, add_request_from_args(args)?).await
}

async fn edit_online(daemon: &mut Daemon, name: &str, args: EditArgs) -> anyhow::Result<String> {
    edit_with(&mut daemon.client, edit_request_from_args(name, &args)?).await
}

fn seed_offline_registry() -> MemoryFile {
    let file = MemoryFile::new();
    Registry {
        version: 2,
        projects: vec![ProjectEntry {
            name: "offline-seeded".to_string(),
            path: "/offline/seeded".to_string(),
            stack: Stack::Rust,
            agent: "claude".to_string(),
            repo: "offline/seeded".to_string(),
            branch: "main".to_string(),
            skip: None,
            actions: ActionFlags {
                iterate: true,
                maintain: false,
                push: true,
                audit: true,
                release: false,
            },
            install: None,
            installs_skill: None,
            notes: Some("seeded directly".to_string()),
            timeout_secs: Some(90),
            audit_exceptions: vec![],
            update_policy: None,
        }],
    }
    .save(file.path())
    .expect("save initial offline registry");
    file
}

fn assert_project_entry_matches_exact(actual: &ProjectEntry, expected: &ProjectEntry) {
    assert_eq!(actual.name, expected.name);
    assert_eq!(actual.path, expected.path);
    assert_eq!(actual.stack, expected.stack);
    assert_eq!(actual.agent, expected.agent);
    assert_eq!(actual.repo, expected.repo);
    assert_eq!(actual.branch, expected.branch);
    assert_eq!(actual.skip, expected.skip);
    assert_eq!(actual.actions.iterate, expected.actions.iterate);
    assert_eq!(actual.actions.maintain, expected.actions.maintain);
    assert_eq!(actual.actions.push, expected.actions.push);
    assert_eq!(actual.actions.audit, expected.actions.audit);
    assert_eq!(actual.actions.release, expected.actions.release);
    match (&actual.install, &expected.install) {
        (Some(InstallConfig::Command(actual)), Some(InstallConfig::Command(expected)))
        | (Some(InstallConfig::Brew(actual)), Some(InstallConfig::Brew(expected))) => {
            assert_eq!(actual, expected);
        }
        (None, None) => {}
        other => panic!("install config mismatch: {other:?}"),
    }
    assert_eq!(actual.notes, expected.notes);
    assert_eq!(actual.timeout_secs, expected.timeout_secs);
    assert_eq!(actual.audit_exceptions, expected.audit_exceptions);
}

fn assert_show_displays_exact_fields(shown: &str, expected: &ProjectEntry) {
    assert!(shown.contains(&format!("Name:      {}", expected.name)));
    assert!(shown.contains(&format!("Path:      {}", expected.path)));
    assert!(shown.contains(&format!("Stack:     {}", expected.stack)));
    assert!(shown.contains(&format!("Agent:     {}", expected.agent)));
    assert!(shown.contains(&format!("Repo:      {}", expected.repo)));
    assert!(shown.contains(&format!("Branch:    {}", expected.branch)));
    match &expected.skip {
        Some(skip) => assert!(shown.contains(&format!("Skip:      {skip}"))),
        None => assert!(shown.contains("Skip:      no")),
    }
    if let Some(notes) = &expected.notes {
        assert!(shown.contains(&format!("Notes:     {notes}")));
    }
    match &expected.install {
        Some(InstallConfig::Command(command)) => {
            assert!(shown.contains(&format!("Install:   command: {command}")));
        }
        Some(InstallConfig::Brew(formula)) => {
            assert!(shown.contains(&format!("Install:   brew: {formula}")));
        }
        None => {}
    }
    match expected.timeout_secs {
        Some(timeout_secs) => assert!(shown.contains(&format!("Timeout:   {timeout_secs}s"))),
        None => assert!(shown.contains("Timeout:   3600s (default)")),
    }
}

fn assert_daemon_project_fields(registry_path: &std::path::Path, expected: &ProjectEntry) {
    let daemon_registry = Registry::load(registry_path).expect("load daemon registry");
    let project = daemon_registry
        .projects
        .iter()
        .find(|project| project.name == expected.name)
        .expect("daemon registry should contain expected project");
    assert_project_entry_matches_exact(project, expected);
}

// ---------------------------------------------------------------------------
// offline
// ---------------------------------------------------------------------------

#[tokio::test]
async fn add_offline_accepts_swift_and_kotlin_stacks() {
    let file = seed_offline_registry();

    for (name, stack) in [("sw", "swift"), ("kt", "kotlin")] {
        let args = SpecArgs {
            audit: true,
            ..add_args(name, stack)
        };
        registry_commands::add_from_args(file.path(), NO_DAEMON, true, args)
            .await
            .unwrap();

        let shown = show_offline(file.path(), name).unwrap();
        assert!(shown.contains(stack), "show renders the stack: {shown}");
    }

    let registry = Registry::load(file.path()).expect("registry must be readable");
    let stacks: Vec<_> = registry.projects.iter().map(|p| p.stack.clone()).collect();
    assert!(stacks.contains(&Stack::Swift) && stacks.contains(&Stack::Kotlin), "{stacks:?}");
}

#[tokio::test]
async fn add_offline_writes_project_to_file() {
    let tmp = init_registry();

    let spec = ProjectSpec {
        name: "test-proj".to_string(),
        path: "/tmp/test-proj".to_string(),
        stack: Stack::Rust,
        agent: "claude".to_string(),
        repo: "owner/test-proj".to_string(),
        branch: "main".to_string(),
        iterate: true,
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
    };

    registry_commands::add(tmp.path(), NO_DAEMON, true, spec)
        .await
        .expect("add offline should succeed");

    let registry = Registry::load(tmp.path()).expect("registry must be readable");
    assert_eq!(registry.projects.len(), 1);
    let p = &registry.projects[0];
    assert_eq!(p.name, "test-proj");
    assert_eq!(p.path, "/tmp/test-proj");
    assert_eq!(p.stack.to_string(), "rust");
    assert_eq!(p.agent, "claude");
    assert_eq!(p.repo, "owner/test-proj");
    assert_eq!(p.branch, "main");
    assert!(p.actions.iterate, "iterate flag should be true");
    assert!(!p.actions.maintain, "maintain flag should be false");
}

#[tokio::test]
async fn add_offline_duplicate_returns_error() {
    let tmp = init_registry();

    let do_add = || {
        registry_commands::add(
            tmp.path(),
            NO_DAEMON,
            true,
            simple_spec("alpha", "/tmp/alpha", Stack::Python),
        )
    };

    do_add().await.expect("first add should succeed");
    let err = do_add().await;
    assert!(err.is_err(), "duplicate project should return an error");
    assert!(
        err.unwrap_err().to_string().contains("already exists"),
        "error message should mention 'already exists'"
    );
}

#[tokio::test]
async fn remove_offline_deletes_project_from_file() {
    let tmp = init_registry();

    registry_commands::add(
        tmp.path(),
        NO_DAEMON,
        true,
        simple_spec("to-remove", "/tmp/to-remove", Stack::Python),
    )
    .await
    .expect("add should succeed");

    registry_commands::remove(tmp.path(), NO_DAEMON, true, "to-remove")
        .await
        .expect("remove offline should succeed");

    let registry = Registry::load(tmp.path()).expect("registry must be readable");
    assert!(registry.projects.is_empty(), "registry should be empty after remove");
}

#[tokio::test]
async fn remove_offline_nonexistent_returns_error() {
    let tmp = init_registry();

    let result = registry_commands::remove(tmp.path(), NO_DAEMON, true, "ghost").await;
    assert!(result.is_err(), "removing nonexistent project should fail");
    assert!(
        result.unwrap_err().to_string().contains("not found"),
        "error message should mention 'not found'"
    );
}

#[tokio::test]
async fn edit_offline_updates_branch() {
    let tmp = init_registry();

    registry_commands::add(
        tmp.path(),
        NO_DAEMON,
        true,
        simple_spec("editable", "/tmp/editable", Stack::TypeScript),
    )
    .await
    .expect("add should succeed");

    let edits = ProjectEdits {
        branch: Some("develop".to_string()),
        ..Default::default()
    };
    registry_commands::edit(tmp.path(), NO_DAEMON, true, "editable", edits)
        .await
        .expect("edit offline should succeed");

    let registry = Registry::load(tmp.path()).expect("registry must be readable");
    assert_eq!(registry.projects[0].branch, "develop", "branch should be updated");
    assert_eq!(registry.projects[0].name, "editable", "name should be unchanged");
}

#[tokio::test]
async fn edit_offline_nonexistent_returns_error() {
    let tmp = init_registry();

    let edits = ProjectEdits {
        branch: Some("develop".to_string()),
        ..Default::default()
    };
    let result = registry_commands::edit(tmp.path(), NO_DAEMON, true, "ghost", edits).await;

    assert!(result.is_err(), "editing nonexistent project should fail");
    assert!(
        result.unwrap_err().to_string().contains("not found"),
        "error message should mention 'not found'"
    );
}

#[test]
fn offline_json_list_returns_empty_array_for_empty_registry() {
    let listed = list_offline(init_registry().path(), true).unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&listed).unwrap(),
        serde_json::json!([])
    );
}

#[test]
fn offline_init_creates_recovery_registry_file() {
    let file = MemoryFile::new();
    let path = file.path().with_file_name("registry.json");

    let output = init_offline(&path).unwrap();

    assert_eq!(output, format!("Created empty registry at {}\n", path.display()));
    let registry = Registry::load(&path).expect("load created offline registry");
    assert_eq!(registry.version, 2);
    assert!(registry.projects.is_empty());
    assert_eq!(
        init_offline(&path).unwrap(),
        format!("Registry already exists at {}\n", path.display())
    );
}

#[test]
fn offline_list_reads_direct_registry_file() {
    let listed = list_offline(seed_offline_registry().path(), false).unwrap();
    assert!(listed.contains("offline-seeded"));
    assert!(listed.contains("iterate, push, audit"));
}

#[test]
fn offline_show_reads_exact_registry_fields() {
    let file = seed_offline_registry();
    let shown = show_offline(file.path(), "offline-seeded").unwrap();
    assert_show_displays_exact_fields(
        &shown,
        &Registry::load(file.path()).expect("load seeded offline registry").projects[0],
    );
    assert!(shown.contains("Actions:   iterate, push, audit"));
}

#[test]
fn offline_remove_mutates_direct_registry_file() {
    let file = seed_offline_registry();

    let output = remove_offline(file.path(), "offline-seeded").unwrap();

    assert_eq!(output, "Removed project 'offline-seeded' from registry.\n");
    let registry = Registry::load(file.path()).expect("load registry after offline remove");
    assert!(
        registry.projects.is_empty(),
        "offline remove must delete the exact project from the direct file store"
    );
}

// ---------------------------------------------------------------------------
// online
// ---------------------------------------------------------------------------

#[tokio::test]
async fn online_list_reads_daemon_registry() {
    let mut daemon = daemon(vec![daemon_project_with_actions("server-only")]);
    let listed = list_with(&mut daemon.client, false).await.unwrap();
    assert!(listed.contains("server-only"));
    assert!(listed.contains("iterate, maintain, audit"));
}

#[tokio::test]
async fn online_json_list_returns_registered_paths() {
    let projects = vec![fully_populated_project("integration-target")];
    let listed = list_with(&mut daemon(projects.clone()).client, true).await.unwrap();
    let entries: Vec<ProjectEntry> = serde_json::from_str(&listed).unwrap();
    assert_eq!(serde_json::to_value(entries).unwrap(), serde_json::to_value(projects).unwrap());
}

#[tokio::test]
async fn online_show_reads_exact_daemon_fields() {
    let expected = fully_populated_project("server-only");
    let mut daemon = daemon(vec![expected.clone()]);
    let shown = show_with(&mut daemon.client, "server-only").await.unwrap();
    assert_show_displays_exact_fields(&shown, &expected);
    assert!(shown.contains("Actions:   iterate, maintain, push, release"));
}

#[tokio::test]
async fn online_mutations_target_daemon_registry() {
    let mut daemon = daemon(vec![]);
    let registry_path = daemon.path("registry.json");

    let args = SpecArgs {
        agent: "codex".to_string(),
        branch: "release".to_string(),
        iterate: true,
        maintain: true,
        push: true,
        audit: true,
        release: true,
        install_command: Some("./install.sh".to_string()),
        timeout_secs: Some(75),
        notes: Some("daemon-owned add".to_string()),
        ..add_args("alpha", "rust")
    };
    assert_eq!(
        add_online(&mut daemon, args).await.unwrap(),
        "Added project 'alpha' to registry.\n"
    );
    assert_daemon_project_fields(&registry_path, &online_added_project());
    let listed = list_with(&mut daemon.client, false).await.unwrap();
    assert!(listed.contains("alpha"), "list reflects daemon-owned registry state: {listed}");
    let shown = show_with(&mut daemon.client, "alpha").await.unwrap();
    assert_show_displays_exact_fields(&shown, &online_added_project());
    assert!(shown.contains("Actions:   iterate, maintain, push, audit, release"));

    let args = EditArgs {
        path: Some("/srv/alpha-edited".to_string()),
        repo: Some("daemon/alpha-edited".to_string()),
        skip: Some("Waiting for deploy".to_string()),
        push: Some(false),
        release: Some(false),
        install_brew: Some("foundry".to_string()),
        timeout_secs: Some(90),
        notes: Some("daemon-owned edit".to_string()),
        ..edit_args()
    };
    assert_eq!(
        edit_online(&mut daemon, "alpha", args).await.unwrap(),
        "Updated project 'alpha'.\n"
    );
    assert_daemon_project_fields(&registry_path, &online_edited_project());
    let shown = show_with(&mut daemon.client, "alpha").await.unwrap();
    assert_show_displays_exact_fields(&shown, &online_edited_project());
    assert!(shown.contains("Actions:   iterate, maintain, audit"));

    assert_eq!(
        remove_with(&mut daemon.client, "alpha").await.unwrap(),
        "Removed project 'alpha' from registry.\n"
    );
    let registry = Registry::load(&registry_path).expect("load daemon registry after remove");
    assert!(registry.projects.is_empty());
}

#[tokio::test]
async fn online_commands_without_a_daemon_name_their_offline_form_and_leave_the_client_file_alone()
{
    assert_unreachable_leaves_the_client_file_alone(
        "foundry registry list --offline",
        async |path| registry_commands::list(path, NO_DAEMON, false, false).await,
    )
    .await;
    assert_unreachable_leaves_the_client_file_alone(
        "foundry registry show alpha --offline",
        async |path| registry_commands::show(path, NO_DAEMON, false, "alpha").await,
    )
    .await;
    assert_unreachable_leaves_the_client_file_alone(
        "foundry registry add --name alpha --offline",
        async |path| {
            let args = add_args("alpha", "rust");
            registry_commands::add_from_args(path, NO_DAEMON, false, args).await
        },
    )
    .await;
    assert_unreachable_leaves_the_client_file_alone(
        "foundry registry remove alpha --offline",
        async |path| registry_commands::remove(path, NO_DAEMON, false, "alpha").await,
    )
    .await;
    assert_unreachable_leaves_the_client_file_alone(
        "foundry registry edit alpha --offline",
        async |path| {
            let args = EditArgs {
                branch: Some("develop".to_string()),
                ..edit_args()
            };
            registry_commands::edit_from_args(path, NO_DAEMON, false, "alpha", args).await
        },
    )
    .await;
}

#[tokio::test]
async fn online_errors_are_typed_and_preserve_daemon_state() {
    let seeded = fully_populated_project("alpha");
    let mut daemon = daemon(vec![seeded.clone()]);
    let both_installs = "daemon error: Client specified an invalid argument — provide at most one of install_command or install_brew";
    let bad_stack = "daemon error: Client specified an invalid argument — invalid stack 'cobol'";
    let no_ghost = "daemon error: Some requested entity was not found — project 'ghost' not found";
    let command = || Some("./install.sh".to_string());
    let brew = || Some("foundry".to_string());

    let results = [
        (
            add_online(&mut daemon, add_args("alpha", "rust")).await,
            "daemon error: Some entity that we attempted to create already exists — project 'alpha' already exists",
        ),
        (show_with(&mut daemon.client, "ghost").await, no_ghost),
        (add_online(&mut daemon, add_args("beta", "cobol")).await, bad_stack),
        (
            add_online(
                &mut daemon,
                SpecArgs {
                    install_command: command(),
                    install_brew: brew(),
                    ..add_args("beta", "rust")
                },
            )
            .await,
            both_installs,
        ),
        (
            edit_online(
                &mut daemon,
                "alpha",
                EditArgs {
                    stack: Some("cobol".to_string()),
                    ..edit_args()
                },
            )
            .await,
            bad_stack,
        ),
        (
            edit_online(
                &mut daemon,
                "alpha",
                EditArgs {
                    install_command: command(),
                    install_brew: brew(),
                    ..edit_args()
                },
            )
            .await,
            both_installs,
        ),
        (remove_with(&mut daemon.client, "ghost").await, no_ghost),
        (
            edit_online(
                &mut daemon,
                "ghost",
                EditArgs {
                    branch: Some("develop".to_string()),
                    ..edit_args()
                },
            )
            .await,
            no_ghost,
        ),
    ];

    for (result, expected) in results {
        assert_eq!(result.expect_err(expected).to_string(), expected);
    }
    assert_daemon_project_fields(&daemon.path("registry.json"), &seeded);
}

#[tokio::test]
async fn online_persist_failures_surface_internal_error_and_leave_daemon_registry_byte_identical() {
    let seeded = online_added_project();
    let mut daemon = daemon(vec![seeded.clone()]);
    let registry_path = daemon.path("registry.json");
    let before = foundry_sdk::files::read(&registry_path).expect("read seeded registry");
    daemon.home.refuse_writes(daemon.home.path());

    let edits = EditArgs {
        repo: Some("daemon/alpha-edited".to_string()),
        ..edit_args()
    };
    for result in [
        add_online(&mut daemon, add_args("beta", "rust")).await,
        edit_online(&mut daemon, "alpha", edits).await,
        remove_with(&mut daemon.client, "alpha").await,
    ] {
        assert_eq!(
            result.expect_err("the registry cannot be saved").to_string(),
            "daemon error: Internal error — failed to persist registry state"
        );
    }

    let shown = show_with(&mut daemon.client, "alpha").await.unwrap();
    assert_show_displays_exact_fields(&shown, &seeded);
    let listed = list_with(&mut daemon.client, false).await.unwrap();
    assert!(listed.contains("alpha"), "daemon state must remain readable: {listed}");
    assert_daemon_project_fields(&registry_path, &seeded);
    assert_eq!(
        foundry_sdk::files::read(&registry_path).expect("read registry after failed mutations"),
        before,
        "failed online mutations must leave the daemon-owned registry bytes unchanged"
    );
}
