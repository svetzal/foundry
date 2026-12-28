//! The `foundry sentinel` commands against the real service, in process.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use foundry_cli::sentinel_commands::{
    self, disable_offline, disable_with, enable_offline, enable_with, list_offline, list_with,
    show_offline, show_with,
};
use foundry_sdk::sentinel::{EmitSpec, Schedule, SentinelEntry, SentinelStore};
use foundry_sdk::test_support::MemoryFile;
use foundry_sdk::throttle::Throttle;
use support::{Daemon, NO_DAEMON, assert_unreachable_leaves_the_client_file_alone, no_projects};

fn daemon_sentinels() -> SentinelStore {
    SentinelStore {
        version: 1,
        sentinels: vec![
            SentinelEntry {
                name: "nightly-maintenance".to_string(),
                schedule: Schedule::Cron("7 4 * * 1".to_string()),
                emit: EmitSpec {
                    event_type: foundry_sdk::event::EventType::MaintenanceCycleStarted,
                    project: "daemon-system".to_string(),
                    throttle: Throttle::DryRun,
                    payload: serde_json::json!({"scope":"daemon-owned","window":"night"}),
                },
                enabled: false,
            },
            SentinelEntry {
                name: "ops-digest".to_string(),
                schedule: Schedule::Cron("11 */6 * * *".to_string()),
                emit: EmitSpec {
                    event_type: foundry_sdk::event::EventType::OpsDigestStarted,
                    project: "daemon-ops".to_string(),
                    throttle: Throttle::Full,
                    payload: serde_json::json!({"kind":"ops","priority":"normal"}),
                },
                enabled: true,
            },
        ],
    }
}

fn daemon() -> Daemon {
    Daemon::new(no_projects(), daemon_sentinels())
}

/// The sentinel `name` with its toggle set to `enabled` and nothing else changed.
fn toggled(name: &str, enabled: bool) -> SentinelEntry {
    SentinelEntry {
        enabled,
        ..daemon_sentinels().find_sentinel(name).expect("seed sentinel exists").clone()
    }
}

/// A store file for `--offline`, holding the same sentinels.
fn offline_store() -> MemoryFile {
    let file = MemoryFile::new();
    daemon_sentinels().save(file.path()).expect("seed offline sentinel store");
    file
}

fn assert_sentinel_file_matches(path: &std::path::Path, expected: &SentinelEntry) {
    let store = SentinelStore::load(path).expect("load sentinel store");
    let actual = store
        .find_sentinel(&expected.name)
        .expect("sentinel store should contain expected entry");
    let Schedule::Cron(actual_cron) = &actual.schedule;
    let Schedule::Cron(expected_cron) = &expected.schedule;
    assert_eq!(actual.name, expected.name);
    assert_eq!(actual_cron, expected_cron);
    assert_eq!(actual.emit.event_type, expected.emit.event_type);
    assert_eq!(actual.emit.project, expected.emit.project);
    assert_eq!(actual.emit.throttle, expected.emit.throttle);
    assert_eq!(actual.emit.payload, expected.emit.payload);
    assert_eq!(actual.enabled, expected.enabled);
}

fn assert_lists_both_sentinels(listed: &str) {
    assert!(listed.contains("nightly-maintenance"));
    assert!(listed.contains("cron: 7 4 * * 1"));
    assert!(listed.contains("maintenance_cycle_started"));
    assert!(listed.contains("daemon-system"));
    assert!(listed.contains("no"));
    assert!(listed.contains("ops-digest"));
    assert!(listed.contains("cron: 11 */6 * * *"));
    assert!(listed.contains("ops_digest_started"));
    assert!(listed.contains("daemon-ops"));
    assert!(listed.contains("yes"));
}

fn assert_shows_every_field(shown: &str) {
    assert!(shown.contains("Name:      nightly-maintenance"));
    assert!(shown.contains("Schedule:  cron: 7 4 * * 1"));
    assert!(shown.contains("Enabled:   no"));
    assert!(shown.contains("Emits:     maintenance_cycle_started"));
    assert!(shown.contains("Project:   daemon-system"));
    assert!(shown.contains("Throttle:  dry_run"));
    assert!(shown.contains(r#"Payload:   {"scope":"daemon-owned","window":"night"}"#));
}

#[tokio::test]
async fn online_list_reads_daemon_owned_sentinels() {
    assert_lists_both_sentinels(&list_with(&mut daemon().client).await.unwrap());
}

#[tokio::test]
async fn online_show_reads_daemon_owned_sentinel() {
    assert_shows_every_field(
        &show_with(&mut daemon().client, "nightly-maintenance").await.unwrap(),
    );
}

#[tokio::test]
async fn online_enable_mutates_daemon_store() {
    let mut daemon = daemon();

    let output = enable_with(&mut daemon.client, "nightly-maintenance").await.unwrap();

    assert_eq!(output, "Enabled sentinel 'nightly-maintenance'.\n");
    assert_sentinel_file_matches(
        &daemon.path("sentinels.json"),
        &toggled("nightly-maintenance", true),
    );
}

#[tokio::test]
async fn online_disable_mutates_daemon_store() {
    let mut daemon = daemon();

    let output = disable_with(&mut daemon.client, "ops-digest").await.unwrap();

    assert_eq!(output, "Disabled sentinel 'ops-digest'.\n");
    assert_sentinel_file_matches(&daemon.path("sentinels.json"), &toggled("ops-digest", false));
}

#[tokio::test]
async fn online_commands_without_a_daemon_name_their_offline_form_and_leave_the_client_file_alone()
{
    assert_unreachable_leaves_the_client_file_alone(
        "foundry sentinel list --offline",
        async |path| sentinel_commands::list(path, NO_DAEMON, false).await,
    )
    .await;
    assert_unreachable_leaves_the_client_file_alone(
        "foundry sentinel show nightly-maintenance --offline",
        async |path| sentinel_commands::show(path, NO_DAEMON, false, "nightly-maintenance").await,
    )
    .await;
    assert_unreachable_leaves_the_client_file_alone(
        "foundry sentinel enable nightly-maintenance --offline",
        async |path| sentinel_commands::enable(path, NO_DAEMON, false, "nightly-maintenance").await,
    )
    .await;
    assert_unreachable_leaves_the_client_file_alone(
        "foundry sentinel disable nightly-maintenance --offline",
        async |path| {
            sentinel_commands::disable(path, NO_DAEMON, false, "nightly-maintenance").await
        },
    )
    .await;
}

#[test]
fn offline_list_reads_direct_file_state() {
    assert_lists_both_sentinels(&list_offline(offline_store().path()).unwrap());
}

#[test]
fn offline_show_reads_direct_file_state() {
    assert_shows_every_field(&show_offline(offline_store().path(), "nightly-maintenance").unwrap());
}

#[test]
fn offline_enable_mutates_direct_file_state() {
    let store = offline_store();

    let output = enable_offline(store.path(), "nightly-maintenance").unwrap();

    assert_eq!(output, "Enabled sentinel 'nightly-maintenance'.\n");
    assert_sentinel_file_matches(store.path(), &toggled("nightly-maintenance", true));
}

#[test]
fn offline_disable_mutates_direct_file_state() {
    let store = offline_store();

    let output = disable_offline(store.path(), "ops-digest").unwrap();

    assert_eq!(output, "Disabled sentinel 'ops-digest'.\n");
    assert_sentinel_file_matches(store.path(), &toggled("ops-digest", false));
}
