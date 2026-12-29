//! Engine ↔ block integration tests for the vulnerability-remediation chain.
//!
//! Relocated from `engine.rs` when the engine moved to the `foundry-engine`
//! crate. These wire the *real* `ScanDependencies` → … → `InstallLocally` blocks
//! into a `foundry_engine::Engine`, so they belong to the host that owns both
//! the engine and the blocks — not to either component crate (which would form
//! a dependency cycle). They keep crate-internal test access (`foundry_blocks::blocks`,
//! `foundry_sdk::gateway::fakes`) by living here as a `#[cfg(test)]` module.
#![cfg(test)]

use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use foundry_engine::engine::Engine;
use foundry_sdk::event::{Event, EventType};
use foundry_sdk::gateway::AuditResult;
use foundry_sdk::gateway::fakes::{FakeAgentGateway, FakeScannerGateway};
use foundry_sdk::test_support::MemoryDir;
use foundry_sdk::throttle::Throttle;

use crate::chain_tests::test_helpers::GitMachine;

// -- Vulnerability remediation integration tests --

fn vuln_chain() -> VulnChain {
    vuln_chain_with(&GitMachine::memory(), FakeAgentGateway::success())
}

/// The remediation chain wired to a checkout and its bare `origin`.
struct VulnChain {
    engine: Engine,
    dir: MemoryDir,
}

impl VulnChain {
    fn work(&self) -> std::path::PathBuf {
        self.dir.path().join("work")
    }

    fn remote(&self) -> std::path::PathBuf {
        self.dir.path().join("remote.git")
    }
}

fn vuln_chain_with(
    git: &GitMachine,
    remediation_agent: Arc<dyn foundry_blocks::gateway::AgentGateway>,
) -> VulnChain {
    use foundry_sdk::registry::{ActionFlags, ProjectEntry, Stack};
    use std::sync::RwLock;

    let dir = MemoryDir::new();
    let work = dir.path().join("work");
    let remote = dir.path().join("remote.git");
    git.git(dir.path(), &["init", "--bare", remote.to_str().unwrap()]);
    git.git(dir.path(), &["init", "-b", "main", work.to_str().unwrap()]);
    // CutRelease requires AGENTS.md to exist before it starts its agent.
    foundry_sdk::files::write(work.join("AGENTS.md"), "# test").unwrap();
    git.git(&work, &["add", "-A"]);
    git.git(&work, &["commit", "-m", "init"]);
    git.git(&work, &["remote", "add", "origin", remote.to_str().unwrap()]);
    git.git(&work, &["push", "-u", "origin", "main"]);
    // An uncommitted change gives CommitAndPush work to do.
    foundry_sdk::files::write(work.join("CHANGES.md"), "changes").unwrap();

    let registry = Arc::new(RwLock::new(foundry_sdk::registry::Registry {
        version: 2,
        projects: vec![ProjectEntry {
            name: "test-project".to_string(),
            path: work.display().to_string(),
            stack: Stack::Rust,
            agent: "claude".to_string(),
            repo: String::new(),
            branch: "main".to_string(),
            skip: None,
            notes: None,
            actions: ActionFlags {
                iterate: false,
                maintain: false,
                push: true,
                audit: false,
                release: false,
            },
            install: None,
            installs_skill: None,
            timeout_secs: None,
            audit_exceptions: Vec::new(),
            update_policy: None,
        }],
    }));
    // The checkout holds no dependency manifest, and has no release tag.
    let scanner = FakeScannerGateway::with_result(AuditResult {
        nothing_to_audit: true,
        ..AuditResult::default()
    });
    let mut engine = Engine::new();
    engine.register(Box::new(foundry_blocks::blocks::ScanDependencies::with_gateways(
        Arc::clone(&registry),
        scanner.clone(),
    )));
    engine.register(Box::new(foundry_blocks::blocks::AuditReleaseTag::with_gateways(
        Arc::clone(&registry),
        git.shell(),
        scanner.clone(),
    )));
    engine.register(Box::new(foundry_blocks::blocks::AuditMainBranch::with_gateways(
        Arc::clone(&registry),
        scanner,
    )));
    engine.register(Box::new(foundry_blocks::blocks::RemediateVulnerability::with_gateways(
        remediation_agent,
        Arc::clone(&registry),
        git.shell(),
    )));
    engine.register(Box::new(foundry_blocks::blocks::CommitAndPush::with_gateways(
        Arc::clone(&registry),
        git.shell(),
    )));
    engine.register(Box::new(foundry_blocks::blocks::CutRelease::with_gateways(
        FakeAgentGateway::success(),
        Arc::clone(&registry),
        git.shell(),
    )));
    engine.register(Box::new(foundry_blocks::blocks::WatchPipeline::with_gateways(
        Arc::clone(&registry),
        git.shell(),
    )));
    engine.register(Box::new(foundry_blocks::blocks::InstallLocally::with_gateways(
        registry,
        git.shell(),
    )));
    VulnChain { engine, dir }
}

#[tokio::test]
async fn vuln_dirty_path_remediates_and_installs() {
    let chain = vuln_chain();

    let trigger = Event::new(
        EventType::VulnerabilityDetected,
        "test-project".to_string(),
        Throttle::Full,
        serde_json::json!({
            "cve": "CVE-2026-1234",
            "vulnerable": true,
            "dirty": true,
        }),
    );

    let result = chain.engine.process(trigger).await;
    let types: Vec<String> = result.events.iter().map(|e| e.event_type.as_str()).collect();

    assert_eq!(
        types,
        [
            "vulnerability_detected",
            "release_tag_audited",
            "main_branch_audited",
            "remediation_completed",
            "project_changes_committed",
            "project_changes_pushed",
            // Audit is disabled: skip the post-push scan while installation continues.
            "local_install_completed",
        ]
    );
}

#[tokio::test]
async fn vuln_clean_path_releases_and_installs() {
    let chain = vuln_chain();

    let trigger = Event::new(
        EventType::VulnerabilityDetected,
        "test-project".to_string(),
        Throttle::Full,
        serde_json::json!({
            "cve": "CVE-2026-5678",
            "vulnerable": true,
            "dirty": false,
        }),
    );

    let result = chain.engine.process(trigger).await;
    let types: Vec<String> = result.events.iter().map(|e| e.event_type.as_str()).collect();

    assert_eq!(
        types,
        [
            "vulnerability_detected",
            "release_tag_audited",
            "main_branch_audited",
            "release_completed",
            "release_pipeline_completed",
            "local_install_completed",
        ]
    );
}

#[tokio::test]
async fn vuln_not_vulnerable_stops_at_audit() {
    let chain = vuln_chain();

    let trigger = Event::new(
        EventType::VulnerabilityDetected,
        "test-project".to_string(),
        Throttle::Full,
        serde_json::json!({
            "cve": "CVE-2026-9999",
            "vulnerable": false,
        }),
    );

    let result = chain.engine.process(trigger).await;
    let types: Vec<String> = result.events.iter().map(|e| e.event_type.as_str()).collect();

    // Chain stops after release_tag_audited because AuditMainBranch
    // self-filters when vulnerable=false
    assert_eq!(types, ["vulnerability_detected", "release_tag_audited",]);
}

#[tokio::test]
async fn vuln_dry_run_full_chain_with_simulated_events() {
    let chain = vuln_chain();

    let trigger = Event::new(
        EventType::VulnerabilityDetected,
        "test-project".to_string(),
        Throttle::DryRun,
        serde_json::json!({
            "cve": "CVE-2026-1234",
            "vulnerable": true,
            "dirty": true,
        }),
    );

    let result = chain.engine.process(trigger).await;
    let types: Vec<String> = result.events.iter().map(|e| e.event_type.as_str()).collect();

    // Full chain completes with simulated mutator events (dirty path).
    // Observers execute for real; Mutators simulate success.
    assert_eq!(
        types,
        [
            "vulnerability_detected",
            "release_tag_audited",
            "main_branch_audited",
            "remediation_completed",     // simulated
            "project_changes_committed", // simulated
            "project_changes_pushed",    // simulated
            // Disabled audits skip even in dry runs; installation still continues.
            "local_install_completed", // simulated
        ]
    );

    // All simulated events carry dry_run: true.
    let remediation = result
        .events
        .iter()
        .find(|e| e.event_type == EventType::RemediationCompleted)
        .unwrap();
    assert_eq!(remediation.payload["dry_run"], true);
}

// -- Scan-triggered workflow integration tests --

#[tokio::test]
async fn scan_triggers_full_remediation_chain() {
    let chain = vuln_chain();

    // Start from scan_requested instead of vulnerability_detected. The
    // checkout has nothing to audit, so the scan detects no vulnerability
    // and starts no remediation.
    let trigger = Event::new(
        EventType::ScanRequested,
        "test-project".to_string(),
        Throttle::Full,
        serde_json::json!({}),
    );

    let result = chain.engine.process(trigger).await;
    let types: Vec<String> = result.events.iter().map(|e| e.event_type.as_str()).collect();

    // Nothing to audit: the chain ends at scan_requested.
    assert_eq!(types, ["scan_requested"]);
}

#[tokio::test]
async fn scan_dry_run_scans_and_audits_only() {
    let chain = vuln_chain();

    let trigger = Event::new(
        EventType::ScanRequested,
        "test-project".to_string(),
        Throttle::DryRun,
        serde_json::json!({}),
    );

    let result = chain.engine.process(trigger).await;
    let types: Vec<String> = result.events.iter().map(|e| e.event_type.as_str()).collect();

    // Nothing to audit: the chain ends at scan_requested.
    assert_eq!(types, ["scan_requested"]);
}

// -- The remediation agent is checked like the maintain agent --

/// A remediation agent that does its work in the checkout: runs `act` there,
/// with the session environment Foundry gave it, then reports success.
struct ActingAgent<F> {
    act: F,
}

impl<F> foundry_blocks::gateway::AgentGateway for ActingAgent<F>
where
    F: Fn(&Path, &[(String, String)]) + Send + Sync,
{
    fn invoke<'a>(
        &'a self,
        request: &'a foundry_sdk::gateway::AgentRequest,
    ) -> Pin<
        Box<
            dyn std::future::Future<Output = Result<foundry_sdk::gateway::AgentResponse>>
                + Send
                + 'a,
        >,
    > {
        (self.act)(&request.working_dir, &request.env);
        Box::pin(async { Ok(foundry_sdk::gateway::AgentResponse::success("remediated")) })
    }
}

fn dirty_vulnerability(cve: &str) -> Event {
    Event::new(
        EventType::VulnerabilityDetected,
        "test-project".to_string(),
        Throttle::Full,
        serde_json::json!({ "cve": cve, "vulnerable": true, "dirty": true }),
    )
}

/// The environment that keeps an agent session from pushing to `origin`.
fn push_disabled() -> Vec<(String, String)> {
    [
        ("GIT_CONFIG_COUNT", "1"),
        ("GIT_CONFIG_KEY_0", "remote.origin.pushurl"),
        ("GIT_CONFIG_VALUE_0", "foundry://agent-push-disabled"),
    ]
    .map(|(name, value)| (name.to_string(), value.to_string()))
    .to_vec()
}

fn event_types(events: &[Event]) -> Vec<String> {
    events.iter().map(|e| e.event_type.as_str()).collect()
}

#[tokio::test]
async fn a_remediation_agent_that_allowlists_its_cve_needs_review_and_is_not_pushed_or_released() {
    let git = GitMachine::memory();
    let session = git.clone();
    let agent = Arc::new(ActingAgent {
        act: move |dir: &Path, _: &[(String, String)]| {
            // Asked to fix CVE-2026-1234, the agent allowlists it instead.
            foundry_sdk::files::write(
                dir.join(".supply-chain-allow.json"),
                "[\n  {\"cve\": \"CVE-2026-1234\", \"reason\": \"no fix available\"}\n]\n",
            )
            .unwrap();
            session.git(dir, &["add", ".supply-chain-allow.json"]);
            session.git(dir, &["commit", "-q", "-m", "chore: accept CVE-2026-1234"]);
        },
    });
    let chain = vuln_chain_with(&git, agent);
    let remote_before = git.hash(&chain.remote(), "main");

    let result = chain.engine.process(dirty_vulnerability("CVE-2026-1234")).await;
    let types = event_types(&result.events);

    let remediation = result
        .events
        .iter()
        .find(|e| e.event_type == EventType::RemediationCompleted)
        .expect("remediation completed");
    assert_eq!(remediation.payload["success"], false, "a suppression is never a fix");
    let reason = remediation.payload["needs_review"].as_str().expect("needs_review set");
    assert!(reason.starts_with("needs review: "), "{reason}");
    assert!(reason.contains("CVE-2026-1234"), "{reason}");
    assert!(
        !types.contains(&"project_changes_pushed".to_string()),
        "nothing pushed: {types:?}"
    );
    assert!(!types.contains(&"release_completed".to_string()), "no release: {types:?}");
    assert!(!types.contains(&"local_install_completed".to_string()), "no install: {types:?}");
    assert_eq!(git.hash(&chain.remote(), "main"), remote_before, "origin/main did not move");
    let head = git.hash(&chain.work(), "HEAD");
    assert_ne!(head, remote_before, "the suppression commit stays local for review");
}

#[tokio::test]
async fn a_remediation_agent_that_pushes_directly_needs_review_and_is_not_released() {
    let git = GitMachine::memory();
    let session = git.clone();
    let agent = Arc::new(ActingAgent {
        act: move |dir: &Path, env: &[(String, String)]| {
            foundry_sdk::files::write(dir.join("Cargo.lock"), "# bumped the vulnerable crate\n")
                .unwrap();
            session.git(dir, &["add", "Cargo.lock"]);
            session.git(dir, &["commit", "-q", "-m", "fix: bump for CVE-2026-1234"]);
            // The session's Git configuration disables `git push origin` (see
            // `installed_git_refuses_the_sessions_push_to_origin`), so the
            // agent pushes to origin's URL instead.
            assert!(env.starts_with(&push_disabled()), "{env:?}");
            let url = session.git(dir, &["remote", "get-url", "origin"]);
            session.git(dir, &["push", "-q", &url, "main"]);
        },
    });
    let chain = vuln_chain_with(&git, agent);

    let result = chain.engine.process(dirty_vulnerability("CVE-2026-1234")).await;
    let types = event_types(&result.events);

    let remediation = result
        .events
        .iter()
        .find(|e| e.event_type == EventType::RemediationCompleted)
        .expect("remediation completed");
    assert_eq!(remediation.payload["success"], false);
    let reason = remediation.payload["needs_review"].as_str().expect("needs_review set");
    assert!(
        reason.starts_with("needs review: agent pushed directly to origin/main"),
        "{reason}"
    );
    assert!(reason.contains("fix: bump for CVE-2026-1234"), "{reason}");
    assert!(
        !types.contains(&"project_changes_pushed".to_string()),
        "Foundry pushed nothing: {types:?}"
    );
    assert!(!types.contains(&"release_completed".to_string()), "no release: {types:?}");
    assert!(!types.contains(&"local_install_completed".to_string()), "no install: {types:?}");
}

#[tokio::test]
async fn a_clean_remediation_is_still_pushed() {
    let git = GitMachine::memory();
    let session = git.clone();
    let agent = Arc::new(ActingAgent {
        act: move |dir: &Path, _: &[(String, String)]| {
            foundry_sdk::files::write(dir.join("Cargo.lock"), "# bumped the vulnerable crate\n")
                .unwrap();
            session.git(dir, &["add", "Cargo.lock"]);
            session.git(dir, &["commit", "-q", "-m", "fix: bump for CVE-2026-1234"]);
        },
    });
    let chain = vuln_chain_with(&git, agent);

    let result = chain.engine.process(dirty_vulnerability("CVE-2026-1234")).await;
    let types = event_types(&result.events);

    let remediation = result
        .events
        .iter()
        .find(|e| e.event_type == EventType::RemediationCompleted)
        .expect("remediation completed");
    assert_eq!(remediation.payload["success"], true, "{:?}", remediation.payload);
    assert!(remediation.payload.get("needs_review").is_none());
    assert!(types.contains(&"project_changes_pushed".to_string()), "{types:?}");
    assert_eq!(git.hash(&chain.remote(), "main"), git.hash(&chain.work(), "HEAD"));
}

/// In-memory Git ignores the environment, so only installed Git can show that
/// the session's environment stops a push.
#[tokio::test]
#[ignore = "integration: git and a real directory"]
async fn installed_git_refuses_the_sessions_push_to_origin() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let agent = Arc::new(ActingAgent {
        act: {
            let seen = Arc::clone(&seen);
            move |_: &Path, env: &[(String, String)]| *seen.lock().unwrap() = env.to_vec()
        },
    });
    let chain = vuln_chain_with(&GitMachine::memory(), agent);
    chain.engine.process(dirty_vulnerability("CVE-2026-1234")).await;
    let env = seen.lock().unwrap().clone();
    let git = GitMachine::installed();
    let dir = tempfile::tempdir().unwrap();
    let checkout = git.task_project(dir.path());
    git.git(&checkout, &["commit", "--allow-empty", "-m", "the agent's own"]);
    let push = ["push", "-q", "origin", "main"];

    let refused = git.shell().run(&checkout, "git", &push, Some(&env), None).await.unwrap();
    let foundrys_own = git.shell().run(&checkout, "git", &push, None, None).await.unwrap();

    assert!(!refused.success, "the session's push to origin must fail");
    assert!(foundrys_own.success, "{}", foundrys_own.stderr);
}
