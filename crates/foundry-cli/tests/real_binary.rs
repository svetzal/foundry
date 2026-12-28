//! The installed `foundry` command, run as a process.
//!
//! What a command decides and prints is proved in process by the other test
//! files and by the unit tests. These show what only the real binary can: the
//! environment it reads, the network it connects over, its exit code, its two
//! output streams and its child processes. They are not part of the gate; run
//! them with `cargo test -p foundry-cli -- --ignored`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use foundry_sdk::event::{Event, EventType};
use foundry_sdk::files::FileProbe as _;
use foundry_sdk::registry::Registry;
use foundry_sdk::sentinel::SentinelStore;
use foundry_sdk::test_support::MemoryDir;
use foundry_sdk::throttle::Throttle;
use foundry_sdk::time::UtcDateTime;
use foundry_sdk::work_item::{WorkItem, WorkItemKind, WorkItemSpec, WorkItemStore, WorkLane};
use foundryd::proto::foundry_server::FoundryServer;
use support::{no_projects, registered_service};
use tempfile::TempDir;

/// Nothing listens on the discard port.
const NOTHING_LISTENS: &str = "http://127.0.0.1:9";

const TRAP: &[u8] = b"not valid json and must stay untouched";

/// A home directory of the command's own, whose client-side stores no command
/// can read.
struct Operator {
    home: TempDir,
}

impl Operator {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".foundry")).unwrap();
        let operator = Self { home };
        for store in operator.stores() {
            std::fs::write(store, TRAP).unwrap();
        }
        operator
    }

    fn stores(&self) -> [PathBuf; 4] {
        [
            "registry.json",
            "campaigns.json",
            "sentinels.json",
            "work-items.json",
        ]
        .map(|name| self.home.path().join(".foundry").join(name))
    }

    fn assert_stores_untouched(&self) {
        for store in self.stores() {
            assert_eq!(std::fs::read(&store).unwrap(), TRAP, "{}", store.display());
        }
        let found = std::fs::read_dir(self.home.path().join(".foundry")).unwrap().count();
        assert_eq!(found, self.stores().len(), "no client-side file may be added");
    }

    /// The command in this home, with none of this host's Foundry settings.
    fn foundry(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_foundry"));
        command.args(args).current_dir(self.home.path());
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("FOUNDRY") {
                command.env_remove(name);
            }
        }
        command
            .env("HOME", self.home.path())
            .env("XDG_CONFIG_HOME", self.home.path().join(".config"));
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.foundry(args).output().unwrap()
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

fn succeeded(output: &Output) -> String {
    assert!(output.status.success(), "{output:?}");
    stdout(output)
}

/// The real service over the stores in `home`, listening on a local port.
async fn listening_daemon(home: &MemoryDir) -> String {
    let (_ctx, service) = registered_service::service_over(
        home.path(),
        no_projects(),
        SentinelStore::default_seed(),
        vec![],
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(FoundryServer::new(service))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
    );
    addr
}

/// A running item whose reason alone is two mebibytes.
fn running_item() -> WorkItem {
    let root = Event::new(
        EventType::ExecutionRequested,
        "alpha".to_string(),
        Throttle::Full,
        serde_json::json!({"project": "alpha", "workflow": "task", "prompt": "x"}),
    );
    let spec = WorkItemSpec {
        project: "alpha".to_string(),
        objective: "objective".to_string(),
        kind: WorkItemKind::Task,
        lane: WorkLane::Interactive,
        origin: "foundry task".to_string(),
        trace_id: Some("a".repeat(32)),
    };
    let mut item = WorkItem::queued(spec, root, UtcDateTime::now());
    item.id = "wi_run".to_string();
    item.start(UtcDateTime::now());
    item.reason = "r".repeat(2 * 1024 * 1024);
    item
}

fn home_with_running_item() -> MemoryDir {
    let home = MemoryDir::new();
    WorkItemStore {
        items: vec![running_item()],
        ..WorkItemStore::default()
    }
    .save(&home.path().join("work-items.json"))
    .unwrap();
    home
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "integration: the foundry binary and a local socket"]
async fn an_online_read_prints_daemon_state_within_the_configured_message_limit() {
    let daemon = home_with_running_item();
    let addr = listening_daemon(&daemon).await;
    let operator = Operator::new();
    let args = ["--addr", &addr, "queue", "show", "wi_run", "--json"];

    let shown: serde_json::Value =
        serde_json::from_str(&succeeded(&operator.run(&args))).expect("only JSON on stdout");
    assert_eq!(shown["id"], "wi_run");

    let limited = operator
        .foundry(&args)
        .env("FOUNDRY_GRPC_MAX_MESSAGE_MIB", "1")
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(1));
    assert!(stderr(&limited).contains("message length too large"), "{limited:?}");
    assert!(stderr(&limited).contains("FOUNDRY_GRPC_MAX_MESSAGE_MIB"), "{limited:?}");
    operator.assert_stores_untouched();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "integration: the foundry binary and a local socket"]
async fn an_online_change_reaches_the_daemon_store_and_no_client_file() {
    let daemon = home_with_running_item();
    let addr = listening_daemon(&daemon).await;
    let operator = Operator::new();

    succeeded(&operator.run(&["--addr", &addr, "sentinel", "disable", "ops-digest"]));
    let sentinels = SentinelStore::load(&daemon.path().join("sentinels.json")).unwrap();
    let changed = sentinels.sentinels.iter().find(|s| s.name == "ops-digest").unwrap();
    assert!(!changed.enabled);

    // The one command whose result is an exit code rather than an error.
    let drained = operator.run(&["--addr", &addr, "pacing", "drain", "--timeout", "1s"]);
    assert_eq!(drained.status.code(), Some(1), "{}", stdout(&drained));
    assert!(stdout(&drained).contains("wi_run  alpha  task"), "{}", stdout(&drained));
    assert!(daemon.path().join("pacing-state.json").present(), "the daemon paused");
    operator.assert_stores_untouched();
}

#[test]
#[ignore = "integration: the foundry binary and a refused connection"]
fn an_unreachable_daemon_fails_the_command_and_leaves_client_files_alone() {
    let operator = Operator::new();
    for (args, hint) in [
        (&["registry", "list"][..], "foundry registry list --offline"),
        (&["registry", "remove", "alpha"], "foundry registry remove alpha --offline"),
        (&["sentinel", "enable", "nightly"], "foundry sentinel enable nightly --offline"),
        (&["queue"], "foundry queue --offline"),
        (&["campaign", "pause", "atlas"], "foundry campaign pause atlas --offline"),
    ] {
        let output = operator.foundry(args).args(["--addr", NOTHING_LISTENS]).output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        assert_eq!(stdout(&output), "", "{args:?}");
        assert_eq!(
            stderr(&output).trim_end(),
            format!(
                "Error: foundryd is not reachable at {NOTHING_LISTENS}; start the daemon or rerun with `{hint}`"
            )
        );
        operator.assert_stores_untouched();
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "integration: the foundry binary and a local socket"]
async fn the_configured_address_is_used_unless_the_flag_names_another() {
    let addr = listening_daemon(&MemoryDir::new()).await;
    let operator = Operator::new();

    let configured = operator
        .foundry(&["status"])
        .env("FOUNDRY_DAEMON_ADDR", &addr)
        .output()
        .unwrap();
    assert_eq!(succeeded(&configured), "No active workflows.\n");

    let overridden = operator
        .foundry(&["--addr", &addr, "status"])
        .env("FOUNDRY_DAEMON_ADDR", NOTHING_LISTENS)
        .output()
        .unwrap();
    assert_eq!(succeeded(&overridden), "No active workflows.\n");
}

/// `FOUNDRY_HOME` moves the whole Foundry home: with no per-path override, the
/// offline registry is read from under it, and the `$HOME/.foundry` copy (here
/// unreadable bytes) is never consulted.
#[test]
#[ignore = "integration: the foundry binary and a real home directory"]
fn foundry_home_relocates_the_default_registry() {
    let operator = Operator::new();
    let data_disk = tempfile::tempdir().unwrap();
    let registry: Registry = serde_json::from_value(serde_json::json!({
        "version": 2,
        "projects": [{"name": "offline-seeded", "path": "/offline/seeded", "stack": "rust",
            "agent": "claude", "repo": "offline/seeded", "branch": "main"}]
    }))
    .unwrap();
    registry.save(&data_disk.path().join("registry.json")).unwrap();

    let output = operator
        .foundry(&["--offline", "registry", "list", "--json"])
        .env("FOUNDRY_HOME", data_disk.path())
        .output()
        .unwrap();

    let listed: serde_json::Value = serde_json::from_str(&succeeded(&output)).unwrap();
    assert_eq!(listed[0]["name"], "offline-seeded", "{listed}");
    operator.assert_stores_untouched();
}

fn log_ending(directory: &Path, suffix: &str) -> PathBuf {
    let logs: Vec<_> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(logs.len(), 2, "one stdout and one stderr log: {logs:?}");
    logs.into_iter()
        .find(|path| path.to_string_lossy().ends_with(suffix))
        .expect("both logs")
}

#[test]
#[ignore = "integration: the foundry binary, a shell and a real log directory"]
fn capture_retains_large_logs_returns_real_exit_and_bounds_failure_output() {
    let logs = tempfile::tempdir().unwrap();
    let output = Operator::new().run(&[
        "capture",
        "--log-dir",
        logs.path().to_str().unwrap(),
        "--",
        "sh",
        "-c",
        "i=0; while [ $i -lt 4000 ]; do echo verbose-build-line; i=$((i+1)); done; echo actual-failure >&2; exit 7",
    ]);
    assert_eq!(output.status.code(), Some(7));
    let text = stdout(&output);
    assert!(text.len() < 5000);
    assert!(text.contains("actual-failure"));
    let full = std::fs::read_to_string(log_ending(logs.path(), "stdout.log")).unwrap();
    assert_eq!(full.lines().count(), 4000);
}

/// An agent session runs `foundry capture -- <command>` without a log
/// directory. Its logs go to the session's scratch directory outside the
/// project checkout, not into the repository.
#[test]
#[ignore = "integration: the foundry binary, a shell and a real log directory"]
fn capture_without_a_log_dir_writes_into_the_session_scratch_directory() {
    let checkout = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let output = Operator::new()
        .foundry(&["capture", "--", "sh", "-c", "echo probe-output"])
        .current_dir(checkout.path())
        .env("FOUNDRY_SCRATCH_DIR", scratch.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let log = log_ending(&scratch.path().join("logs"), "stdout.log");
    assert_eq!(std::fs::read_to_string(log).unwrap(), "probe-output\n");
    assert_eq!(
        std::fs::read_dir(checkout.path()).unwrap().count(),
        0,
        "nothing is written into the working directory"
    );
}
