//! Command lines, parsed and dispatched in process: which command each one
//! reaches, with which arguments, and what `--help` says.
//!
//! There is no daemon, so an online command ends in the unreachable message,
//! which names the command that was reached. Commands that ask this host for
//! its name before they connect are checked by parsing alone.

use foundry_sdk::files::{self, FileProbe as _};
use foundry_sdk::registry::{ActionFlags, InstallConfig, ProjectEntry, Registry, Stack};
use foundry_sdk::sentinel::SentinelStore;
use foundry_sdk::test_support::MemoryDir;

use super::*;
use crate::daemon::unreachable_message;

/// Not a URI, so connecting fails before any socket is opened.
const NO_DAEMON: &str = "no daemon here";

fn paths_in(home: &MemoryDir) -> ClientPaths {
    ClientPaths {
        registry: home.path().join("registry.json"),
        campaigns: home.path().join("campaigns.json"),
        sentinels: home.path().join("sentinels.json"),
        work_items: home.path().join("work-items.json"),
        events_dir: home.path().join("events"),
    }
}

/// Run `foundry <args>` with the client-side files in `home` and no daemon.
async fn foundry(home: &MemoryDir, args: &[&str]) -> Result<()> {
    let cli = Cli::try_parse_from(std::iter::once(&"foundry").chain(args))
        .unwrap_or_else(|error| panic!("{args:?} must parse: {error}"));
    dispatch_command(cli, NO_DAEMON, &paths_in(home)).await
}

async fn refusal(home: &MemoryDir, args: &[&str]) -> String {
    match foundry(home, args).await {
        Ok(()) => panic!("{args:?} must fail with no daemon"),
        Err(error) => error.to_string(),
    }
}

/// The help text clap prints for `foundry <args>`.
fn help(args: &[&str]) -> String {
    match Cli::try_parse_from(std::iter::once(&"foundry").chain(args)) {
        Err(error) if error.kind() == clap::error::ErrorKind::DisplayHelp => error.to_string(),
        Err(error) => panic!("{args:?} must print help: {error}"),
        Ok(_) => panic!("{args:?} must print help"),
    }
}

#[test]
fn foundry_help_lists_queue_reads_and_owner_controls() {
    let out = help(&["--help"]);
    for expected in [
        "queue",
        "queue show",
        "queue open",
        "queue answer",
        "queue close",
        "queue cancel",
    ] {
        assert!(out.contains(expected), "`foundry --help` should name '{expected}':\n{out}");
    }
}

#[test]
fn queue_help_lists_reads_owner_controls_and_both_flags() {
    let out = help(&["queue", "--help"]);
    for expected in [
        "queue show",
        "queue open",
        "show",
        "open",
        "answer",
        "close",
        "cancel",
        "--json",
        "--offline",
    ] {
        assert!(
            out.contains(expected),
            "`foundry queue --help` should name '{expected}':\n{out}"
        );
    }
}

/// Online command lines, each with the offline form its refusal names.
const ONLINE: &[(&[&str], &str)] = &[
    (&["sentinel", "list"], "foundry sentinel list --offline"),
    (&["sentinel", "show", "nightly"], "foundry sentinel show nightly --offline"),
    (&["sentinel", "enable", "nightly"], "foundry sentinel enable nightly --offline"),
    (
        &["sentinel", "disable", "nightly"],
        "foundry sentinel disable nightly --offline",
    ),
    (&["registry", "list"], "foundry registry list --offline"),
    (&["registry", "show", "alpha"], "foundry registry show alpha --offline"),
    (&["registry", "edit", "alpha"], "foundry registry edit alpha --offline"),
    (&["registry", "remove", "alpha"], "foundry registry remove alpha --offline"),
    (&["queue"], "foundry queue --offline"),
    (&["queue", "--json"], "foundry queue --offline"),
    (&["queue", "open"], "foundry queue open --offline"),
    (
        &["queue", "open", "--source", "campaign:recorded", "--json"],
        "foundry queue open --source campaign:recorded --offline",
    ),
    (
        &["queue", "--source", "campaign:recorded", "open"],
        "foundry queue open --source campaign:recorded --offline",
    ),
    (
        &["queue", "show", "wi_running", "--json"],
        "foundry queue show wi_running --offline",
    ),
    (&["campaign", "list"], "foundry campaign list --offline"),
    (
        &["campaign", "show", "atlas", "--json"],
        "foundry campaign show atlas --offline",
    ),
    (
        &["campaign", "report", "atlas", "--json"],
        "foundry campaign report atlas --offline",
    ),
    (&["campaign", "pause", "atlas"], "foundry campaign pause atlas --offline"),
    (
        &["campaign", "resume", "atlas", "--add-cycles", "2"],
        "foundry campaign resume atlas --offline",
    ),
    (
        &[
            "campaign",
            "decide",
            "atlas",
            "--decision",
            "Go",
            "--add-cycles",
            "1",
        ],
        "foundry campaign decide atlas --offline",
    ),
    (
        &["campaign", "complete", "atlas", "--reason", "Done"],
        "foundry campaign complete atlas --offline",
    ),
    (
        &[
            "campaign",
            "cancel",
            "atlas",
            "--reason",
            "Stop",
            "--now",
            "--discard-work",
        ],
        "foundry campaign cancel atlas --offline",
    ),
    (
        &["campaign", "advance", "atlas", "--origin", "by hand"],
        "foundry campaign advance atlas --offline",
    ),
    (
        &[
            "campaign",
            "recover",
            "atlas",
            "--recovery",
            "r1",
            "--evidence",
            "Fixed",
            "--json",
        ],
        "foundry campaign show <name> --offline",
    ),
    (
        &[
            "initiative",
            "recover",
            "shared",
            "--recovery",
            "r1",
            "--evidence",
            "Fixed",
        ],
        "foundry initiative show <name> --offline",
    ),
    (
        &["initiative", "show", "shared", "--json"],
        "foundry initiative --offline <command>",
    ),
    (
        &[
            "initiative",
            "decide",
            "shared",
            "--question",
            "q1",
            "--decision",
            "Yes",
        ],
        "foundry initiative --offline <command>",
    ),
    (
        &["initiative", "note", "shared", "--text", "Landed", "--json"],
        "foundry initiative --offline <command>",
    ),
    (
        &[
            "initiative",
            "derive",
            "--from",
            "et:goal:g1",
            "--projects",
            "a,b",
            "--authorized-by",
            "Owner",
            "--integration-gates",
            "gates.json",
        ],
        "foundry initiative --offline <command>",
    ),
    (&["finding", "list", "shared"], "foundry --offline finding <command>"),
    (&["pacing", "show", "--json"], "foundry pacing show --offline"),
    (
        &["history", "2026-07-01", "--project", "alpha"],
        "foundry --offline history 2026-07-01 --project alpha",
    ),
];

#[tokio::test]
async fn each_online_command_line_reaches_its_command_and_names_its_offline_form() {
    let home = MemoryDir::new();
    for (args, hint) in ONLINE {
        assert_eq!(
            refusal(&home, args).await,
            unreachable_message(NO_DAEMON, Some(hint)),
            "{args:?}"
        );
    }
}

#[tokio::test]
async fn commands_with_no_offline_form_say_only_that_the_daemon_is_unreachable() {
    let home = MemoryDir::new();
    for args in [
        &["status", "--span", "0123456789abcdef"][..],
        &["trace", "evt_1", "--verbose", "--flat"],
        &["watch", "--project", "alpha"],
        &["queue", "reconcile", "--prune-branches"],
        &[
            "queue", "close", "wi_1", "--reason", "Settled", "--origin", "desk",
        ],
        &["queue", "cancel", "wi_1", "--origin", "desk"],
        &[
            "queue", "resume", "wi_1", "--after", "wi_0", "--origin", "desk",
        ],
        &["queue", "hold", "wi_1"],
        &["queue", "release", "wi_1"],
        &["queue", "answer", "ex1", "--option", "close"],
        &["pacing", "pause", "--lane", "campaign"],
        &["pacing", "resume"],
        &["pacing", "drain", "--timeout", "1s"],
    ] {
        assert_eq!(refusal(&home, args).await, unreachable_message(NO_DAEMON, None), "{args:?}");
    }
}

#[tokio::test]
async fn commands_that_need_the_daemon_refuse_offline_wherever_the_flag_stands() {
    let home = MemoryDir::new();
    for args in [
        &["queue", "reconcile", "--offline"][..],
        &["--offline", "queue", "close", "wi_1", "--reason", "Settled"],
        &["queue", "cancel", "wi_1", "--offline"],
        &["queue", "resume", "wi_1", "--offline"],
        &["queue", "hold", "wi_1", "--offline"],
        &["queue", "release", "wi_1", "--offline"],
        &["queue", "answer", "ex1", "--option", "close", "--offline"],
        &["--offline", "pacing", "pause"],
        &["pacing", "resume", "--offline"],
        &["pacing", "drain", "--offline"],
    ] {
        let error = refusal(&home, args).await;
        assert!(error.contains("--offline is not supported"), "{args:?}: {error}");
    }
}

#[tokio::test]
async fn source_is_refused_outside_the_list_forms() {
    let error =
        refusal(&MemoryDir::new(), &["queue", "show", "wi_1", "--source", "campaign:recorded"])
            .await;
    assert_eq!(error, "--source applies to `foundry queue` and `foundry queue open` only");
}

#[tokio::test]
async fn offline_reads_of_missing_stores_succeed_and_create_nothing() {
    let home = MemoryDir::new();
    for args in [
        &["queue", "--offline"][..],
        &["--offline", "queue", "open", "--json"],
        &["campaign", "list", "--offline"],
    ] {
        foundry(&home, args).await.unwrap();
        assert_eq!(files::read_dir(home.path()).unwrap().count(), 0, "{args:?}");
    }
}

#[tokio::test]
async fn sentinel_command_lines_change_the_offline_store_they_name() {
    let home = MemoryDir::new();
    let path = paths_in(&home).sentinels;
    SentinelStore::default_seed().save(&path).unwrap();
    let enabled = || {
        let store = SentinelStore::load(&path).unwrap();
        store.sentinels.iter().find(|s| s.name == "ops-digest").unwrap().enabled
    };

    foundry(&home, &["--offline", "sentinel", "list"]).await.unwrap();
    foundry(&home, &["sentinel", "show", "ops-digest", "--offline"]).await.unwrap();
    foundry(&home, &["sentinel", "--offline", "disable", "ops-digest"])
        .await
        .unwrap();
    assert!(!enabled());
    foundry(&home, &["--offline", "sentinel", "enable", "ops-digest"])
        .await
        .unwrap();
    assert!(enabled());
}

const INIT_REFUSAL: &str =
    "`foundry registry init` is an offline recovery command; rerun with `--offline`";

#[tokio::test]
async fn online_init_without_offline_leaves_absent_client_registry_absent() {
    let home = MemoryDir::new();
    assert_eq!(refusal(&home, &["registry", "init"]).await, INIT_REFUSAL);
    assert!(!paths_in(&home).registry.present());
}

#[tokio::test]
async fn online_init_without_offline_leaves_client_registry_byte_identical() {
    let home = MemoryDir::new();
    let path = paths_in(&home).registry;
    files::write(&path, b"not valid json").unwrap();
    assert_eq!(refusal(&home, &["registry", "init"]).await, INIT_REFUSAL);
    assert_eq!(files::read(&path).unwrap(), b"not valid json");
}

/// A Foundry home whose registry `foundry --offline registry init` created.
async fn initialised_home() -> MemoryDir {
    let home = MemoryDir::new();
    foundry(&home, &["--offline", "registry", "init"]).await.unwrap();
    home
}

/// The one project in the registry, as the JSON the store holds.
fn registered(home: &MemoryDir) -> serde_json::Value {
    let registry = Registry::load(&paths_in(home).registry).unwrap();
    assert_eq!(registry.projects.len(), 1);
    serde_json::to_value(&registry.projects[0]).unwrap()
}

fn json(entry: &ProjectEntry) -> serde_json::Value {
    serde_json::to_value(entry).unwrap()
}

/// What [`add_alpha`] registers.
fn alpha() -> ProjectEntry {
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

/// Register a project with every action and optional field given.
async fn add_alpha(home: &MemoryDir) {
    foundry(
        home,
        &[
            "--offline",
            "registry",
            "add",
            "--name",
            "alpha",
            "--path",
            "/srv/alpha",
            "--stack",
            "rust",
            "--agent",
            "codex",
            "--repo",
            "daemon/alpha",
            "--branch",
            "release",
            "--iterate",
            "--maintain",
            "--push",
            "--audit",
            "--release",
            "--install-command",
            "./install.sh",
            "--timeout-secs",
            "75",
            "--notes",
            "daemon-owned add",
        ],
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn registry_add_carries_every_argument_into_the_entry() {
    let home = initialised_home().await;
    add_alpha(&home).await;
    assert_eq!(registered(&home), json(&alpha()));
    foundry(&home, &["--offline", "registry", "list", "--json"]).await.unwrap();
    foundry(&home, &["registry", "show", "alpha", "--offline"]).await.unwrap();
}

#[tokio::test]
async fn offline_add_writes_exact_registry_fields() {
    let home = initialised_home().await;
    foundry(
        &home,
        &[
            "--offline",
            "registry",
            "add",
            "--name",
            "offline-added",
            "--path",
            "/offline/added",
            "--stack",
            "rust",
            "--agent",
            "claude",
            "--repo",
            "offline/added",
            "--iterate",
            "--maintain",
            "--notes",
            "added via offline cli",
        ],
    )
    .await
    .unwrap();
    assert_eq!(
        registered(&home),
        json(&ProjectEntry {
            name: "offline-added".to_string(),
            path: "/offline/added".to_string(),
            agent: "claude".to_string(),
            repo: "offline/added".to_string(),
            branch: "main".to_string(),
            actions: ActionFlags {
                iterate: true,
                maintain: true,
                ..ActionFlags::default()
            },
            install: None,
            notes: Some("added via offline cli".to_string()),
            timeout_secs: None,
            ..alpha()
        })
    );
}

#[tokio::test]
async fn registry_edit_changes_exactly_the_fields_its_arguments_name() {
    let home = initialised_home().await;
    add_alpha(&home).await;
    foundry(
        &home,
        &[
            "--offline",
            "registry",
            "edit",
            "alpha",
            "--path",
            "/srv/alpha-edited",
            "--repo",
            "daemon/alpha-edited",
            "--skip",
            "Waiting for deploy",
            "--push",
            "false",
            "--release",
            "false",
            "--install-brew",
            "foundry",
            "--timeout-secs",
            "90",
            "--notes",
            "daemon-owned edit",
        ],
    )
    .await
    .unwrap();
    let edited = ProjectEntry {
        path: "/srv/alpha-edited".to_string(),
        repo: "daemon/alpha-edited".to_string(),
        skip: Some("Waiting for deploy".to_string()),
        actions: ActionFlags {
            push: false,
            release: false,
            ..alpha().actions
        },
        install: Some(InstallConfig::Brew("foundry".to_string())),
        timeout_secs: Some(90),
        notes: Some("daemon-owned edit".to_string()),
        ..alpha()
    };
    assert_eq!(registered(&home), json(&edited));

    foundry(
        &home,
        &[
            "--offline",
            "registry",
            "edit",
            "alpha",
            "--branch",
            "develop",
            "--release",
            "true",
        ],
    )
    .await
    .unwrap();
    assert_eq!(
        registered(&home),
        json(&ProjectEntry {
            branch: "develop".to_string(),
            actions: ActionFlags {
                push: false,
                ..alpha().actions
            },
            ..edited
        })
    );
}

/// The command line lets both install forms through; the command refuses them.
#[tokio::test]
async fn registry_edit_refuses_two_install_forms_and_changes_nothing() {
    let home = initialised_home().await;
    add_alpha(&home).await;
    let error = refusal(
        &home,
        &[
            "--offline",
            "registry",
            "edit",
            "alpha",
            "--install-command",
            "./install.sh",
            "--install-brew",
            "foundry",
        ],
    )
    .await;
    assert!(
        error.contains("provide at most one of install_command or install_brew"),
        "{error}"
    );
    assert_eq!(registered(&home), json(&alpha()));
}
