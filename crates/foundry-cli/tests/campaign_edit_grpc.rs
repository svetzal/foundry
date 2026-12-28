//! `foundry campaign add` probe output and `foundry campaign edit` against the
//! real service, in process. The daemon runs done gates through a fake shell.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::sync::Arc;

use foundry_cli::campaign_commands::{add_with, edit_with};
use foundry_sdk::campaign::CampaignStatus;
use foundry_sdk::gateway::fakes::FakeShellGateway;
use foundry_sdk::registry::{ActionFlags, ProjectEntry, Registry, Stack};
use foundry_sdk::sentinel::SentinelStore;
use support::{Daemon, home_with_campaigns};

/// A daemon with one registered project, whose done gates run on `shell`.
fn daemon_with_gates(shell: Arc<FakeShellGateway>) -> Daemon {
    let home = home_with_campaigns(vec![]);
    foundry_sdk::files::create_dir(home.path().join("repo")).unwrap();
    let registry = Registry {
        version: 2,
        projects: vec![ProjectEntry {
            name: "test-project".to_string(),
            path: home.path().join("repo").display().to_string(),
            stack: Stack::Rust,
            agent: "codex".to_string(),
            repo: "test/project".to_string(),
            branch: "main".to_string(),
            skip: None,
            actions: ActionFlags::default(),
            install: None,
            installs_skill: None,
            notes: None,
            timeout_secs: None,
            audit_exceptions: vec![],
            update_policy: None,
        }],
    };
    Daemon::adjusted(home, registry, SentinelStore::default_seed(), vec![], |service| {
        service.with_shell(shell)
    })
}

/// The author sees the lexical gate's false positive in the add output, then
/// corrects the gate with edit and sees the new probe, all before any cycle.
#[tokio::test]
async fn add_prints_trunk_gate_probes_and_edit_prints_the_new_ones() {
    let shell = FakeShellGateway::sequence(vec![
        foundry_blocks::shell::CommandResult {
            stdout: "README.md:12: no real network in tests".to_string(),
            stderr: String::new(),
            exit_code: 1,
            success: false,
        },
        foundry_blocks::shell::CommandResult {
            stdout: String::new(),
            stderr: String::new(),
            exit_code: 0,
            success: true,
        },
    ]);
    let mut daemon = daemon_with_gates(shell.clone());

    let definition = serde_json::json!({
        "name": "no-network",
        "project": "test-project",
        "mission": "Stub the network in tests",
        "authorized_by": "owner",
        "done_evidence": [{"kind": "gate", "command": "! rg -n network .", "required": true}]
    });
    let added = add_with(&mut daemon.client, definition.to_string())
        .await
        .expect("add succeeds even though the gate fails");
    assert!(added.contains("Status:     staged"), "{added}");
    assert!(added.contains("Done gates on trunk"), "{added}");
    assert!(
        added.contains("  campaign_done_1 [required] FAIL (exit 1): ! rg -n network ."),
        "{added}"
    );
    assert!(added.contains("      README.md:12: no real network in tests"), "{added}");

    let edited = edit_with(
        &mut daemon.client,
        "no-network",
        r#"[{"kind":"gate","command":"! rg -n 'TcpStream::connect' src","required":true}]"#.into(),
        "the gate matched README text",
    )
    .await
    .expect("edit succeeds");
    assert!(
        edited.contains("Done evidence amended: the gate matched README text"),
        "{edited}"
    );
    assert!(
        edited.contains("    previous:    gate [required]: ! rg -n network ."),
        "{edited}"
    );
    assert!(
        edited.contains(
            "  campaign_done_1 [required] PASS (exit 0): ! rg -n 'TcpStream::connect' src"
        ),
        "{edited}"
    );

    assert_eq!(daemon.campaigns().find("no-network").unwrap().status, CampaignStatus::Staged);
    assert_eq!(shell.invocations().len(), 2);
}

/// A refused edit surfaces the daemon's reason.
#[tokio::test]
async fn edit_of_an_unknown_campaign_reports_not_found() {
    let mut daemon = daemon_with_gates(FakeShellGateway::success());

    let error = edit_with(
        &mut daemon.client,
        "missing",
        r#"[{"kind":"review","statement":"done"}]"#.into(),
        "why",
    )
    .await
    .expect_err("unknown campaign");
    assert!(error.to_string().contains("campaign 'missing' not found"), "{error}");
}
