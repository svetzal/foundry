//! `foundry campaign add` probe output and `foundry campaign edit` against the
//! real service, in process. The daemon runs done gates through a fake shell.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::sync::Arc;

use foundry_cli::campaign_commands::{
    ShowPaths, add_with, edit_prompt_limit_offline, edit_prompt_limit_with, edit_with,
    show_offline, show_with,
};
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

/// Online and offline apply the same rule, and `show` prints the new limit
/// from either.
#[tokio::test]
async fn a_prompt_limit_changes_and_shows_alike_online_and_offline() {
    let shell = FakeShellGateway::success();
    let mut daemon = daemon_with_gates(shell.clone());
    let definition = serde_json::json!({
        "name": "atlas",
        "project": "test-project",
        "mission": "Ship it",
        "authorized_by": "owner",
        "done_evidence": [{"kind": "review", "statement": "shipped"}]
    });
    add_with(&mut daemon.client, definition.to_string()).await.expect("add");

    let edited = edit_prompt_limit_with(&mut daemon.client, "atlas", 131_072, "long mission")
        .await
        .expect("edit succeeds");
    let line = "Formation prompt limit: 131072 bytes\n";
    assert!(edited.contains(line), "{edited}");
    assert!(edited.contains("changed from 65536 to 131072 bytes: long mission"), "{edited}");
    assert!(!edited.contains("Done gates"), "{edited}");
    assert!(shell.invocations().is_empty());
    assert!(show_with(&mut daemon.client, "atlas", false).await.unwrap().contains(line));
    let shown = show_with(&mut daemon.client, "atlas", true).await.unwrap();
    let shown: serde_json::Value = serde_json::from_str(&shown).unwrap();
    assert_eq!(shown["formation_prompt_bytes"], 131_072);
    let error = edit_prompt_limit_with(&mut daemon.client, "atlas", 131_072, "long mission")
        .await
        .expect_err("a retry is refused");
    assert!(error.to_string().contains("nothing to apply"), "{error}");

    let home = foundry_sdk::test_support::MemoryDir::new();
    let path = home.path().join("campaigns.json");
    daemon.campaigns().save(&path).unwrap();
    let edited = edit_prompt_limit_offline(&path, "atlas", 262_144, "longer").expect("offline");
    assert!(edited.contains("changed from 131072 to 262144 bytes: longer"), "{edited}");
    let before = foundry_sdk::files::read(&path).unwrap();
    for (bytes, reason, message) in [
        (262_144, "longer", "nothing to apply"),
        (0, "why", "greater than zero"),
        (65_536, " ", "non-empty reason"),
    ] {
        let error = edit_prompt_limit_offline(&path, "atlas", bytes, reason).unwrap_err();
        assert!(error.to_string().contains(message), "{error}");
    }
    assert_eq!(foundry_sdk::files::read(&path).unwrap(), before, "a refusal saves nothing");
    let paths = ShowPaths {
        campaigns: &path,
        work_items: &home.path().join("work-items.json"),
        events_dir: &home.path().join("events"),
    };
    let shown = show_offline(paths, "atlas", true).unwrap();
    let shown: serde_json::Value = serde_json::from_str(&shown).unwrap();
    assert_eq!(shown["formation_prompt_bytes"], 262_144);
}
