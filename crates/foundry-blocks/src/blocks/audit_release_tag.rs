use std::pin::Pin;
use std::sync::{Arc, RwLock};

use foundry_sdk::event::{Event, EventType};
use foundry_sdk::payload::{ReleaseTagAuditedPayload, VulnerabilityDetectedPayload};
use foundry_sdk::registry::Registry;
use foundry_sdk::task_block::{BlockKind, TaskBlock, TaskBlockResult};

use crate::gateway::{ScannerGateway, ShellGateway};

use super::single_event_result;

/// Scans a release tag for known vulnerabilities.
/// Observer — always runs regardless of throttle.
///
/// Sinks on:
/// - `VulnerabilityDetected` — reads vulnerability info from the trigger payload.
/// - `ProjectChangesPushed` — post-push audit: looks up the project in the
///   registry and scans when auditing is enabled; emits nothing when the project
///   is unknown or auditing is disabled.
pub struct AuditReleaseTag {
    registry: Arc<RwLock<Registry>>,
    shell: Arc<dyn ShellGateway>,
    scanner: Arc<dyn ScannerGateway>,
}

impl AuditReleaseTag {
    /// Create a new `AuditReleaseTag` block with no registered projects.
    pub fn new() -> Self {
        Self {
            registry: Arc::new(RwLock::new(Registry {
                version: 2,
                projects: vec![],
            })),
            shell: Arc::new(crate::gateway::ProcessShellGateway),
            scanner: Arc::new(crate::gateway::ProcessScannerGateway),
        }
    }

    /// Create a new `AuditReleaseTag` block backed by the given registry.
    pub fn with_registry(registry: Arc<RwLock<Registry>>) -> Self {
        Self {
            registry,
            shell: Arc::new(crate::gateway::ProcessShellGateway),
            scanner: Arc::new(crate::gateway::ProcessScannerGateway),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn with_gateways(
        registry: Arc<RwLock<Registry>>,
        shell: Arc<dyn ShellGateway>,
        scanner: Arc<dyn ScannerGateway>,
    ) -> Self {
        Self {
            registry,
            shell,
            scanner,
        }
    }
}

impl Default for AuditReleaseTag {
    fn default() -> Self {
        Self::new()
    }
}

impl AuditReleaseTag {
    /// Handle the `ProjectChangesPushed` trigger path.
    ///
    /// Scans registered projects with auditing enabled. Unknown projects and
    /// disabled audits return no events and make no claim about advisory coverage.
    fn audit_after_push(
        &self,
        trigger: &Event,
    ) -> Pin<Box<dyn std::future::Future<Output = anyhow::Result<TaskBlockResult>> + Send + '_>>
    {
        let project = trigger.project.clone();
        let throttle = trigger.throttle;

        let entry = match super::read_registry(&self.registry) {
            Ok(guard) => guard.find_project(&project).cloned(),
            Err(e) => return Box::pin(async move { Err(e) }),
        };
        let scanner = Arc::clone(&self.scanner);

        // Domain skip: when the project is not in the registry this block has no
        // audit target, so it returns an empty result to halt the chain.  This
        // is not a routing guard — the block legitimately sinks on every
        // ProjectChangesPushed event and decides at runtime whether to act.
        // Per the accepts() convention, this stays in execute() because "project
        // unknown" is a meaningful runtime condition, not a payload filter.
        let Some(entry) = entry else {
            tracing::info!(%project, "project not in registry, skipping post-push audit");
            return skip!("Skipped: project not in registry");
        };

        if !entry.actions.audit {
            tracing::info!(%project, "audit disabled in registry, skipping post-push audit");
            return skip!("Skipped: post-push audit disabled in registry");
        }

        tracing::info!(%project, stack = %entry.stack, path = %entry.path, "post-push audit");

        Box::pin(async move {
            let path = std::path::Path::new(&entry.path);
            let audit_result = match crate::scanner::audit_outcome(
                scanner.run_audit(path, &entry.stack).await,
            ) {
                Err(msg) => {
                    tracing::warn!(
                        project = %project,
                        error = %msg,
                        "post-push audit scanner failed"
                    );
                    #[allow(
                        clippy::expect_used,
                        reason = "ReleaseTagAuditedPayload is infallibly serializable (Payload Conventions, AGENTS.md)"
                    )]
                    let event_payload = Event::serialize_payload(&ReleaseTagAuditedPayload {
                        project: project.clone(),
                        cve: "none".to_string(),
                        tag: String::new(),
                        vulnerable: false,
                        dirty: Some(false),
                        scan_error: Some(msg.clone()),
                    })
                    .expect("ReleaseTagAuditedPayload is infallibly serializable");
                    // Not ok: a scan that did not run must never read as
                    // success. The event still flows so the summary can list it.
                    let mut result = single_event_result(
                        format!("Post-push audit: scanner failed: {msg}"),
                        EventType::ReleaseTagAudited,
                        project,
                        throttle,
                        event_payload,
                    );
                    result.success = false;
                    return Ok(result);
                }
                Ok(result) => result,
            };
            let allowlist = crate::scanner::read_allowlist_or_empty(&project, path);
            let triage = crate::scanner::triage_findings(
                &audit_result,
                &entry.audit_exceptions,
                &allowlist,
                foundry_sdk::time::local_today(),
            );
            let note = crate::scanner::acceptance_note(&triage);
            let reported = triage.live;
            let vulnerable = !reported.is_empty();
            let cve = reported
                .first()
                .and_then(|v| v.cve.clone())
                .unwrap_or_else(|| "none".to_string());

            #[allow(
                clippy::expect_used,
                reason = "ReleaseTagAuditedPayload is infallibly serializable (Payload Conventions, AGENTS.md)"
            )]
            let event_payload = Event::serialize_payload(&ReleaseTagAuditedPayload {
                project: project.clone(),
                cve: cve.clone(),
                tag: String::new(),
                vulnerable,
                dirty: Some(false),
                scan_error: None,
            })
            .expect("ReleaseTagAuditedPayload is infallibly serializable");
            Ok(single_event_result(
                format!(
                    "Post-push audit: {} vulnerable={vulnerable}{note}{}",
                    entry.stack,
                    below_threshold_note(audit_result.below_threshold)
                ),
                EventType::ReleaseTagAudited,
                project,
                throttle,
                event_payload,
            ))
        })
    }

    /// Handle the `VulnerabilityDetected` trigger path.
    ///
    /// Checks out the latest release tag, runs the appropriate scanner, restores
    /// the original branch, and emits a `ReleaseTagAudited` event.  Falls back
    /// to the trigger payload when the project is not registered or git/scanner
    /// operations fail.
    fn audit_after_vulnerability_detected(
        &self,
        trigger: &Event,
    ) -> Pin<Box<dyn std::future::Future<Output = anyhow::Result<TaskBlockResult>> + Send + '_>>
    {
        let project = trigger.project.clone();
        let throttle = trigger.throttle;

        let p = parse_payload!(trigger, VulnerabilityDetectedPayload);
        let payload_cve = p.cve;
        let payload_vulnerable = p.vulnerable;
        let payload_dirty = Some(p.dirty);

        // Look up the project entry in the registry.
        let entry = match super::read_registry(&self.registry) {
            Ok(guard) => guard.find_project(&project).cloned(),
            Err(e) => return Box::pin(async move { Err(e) }),
        };
        let shell = Arc::clone(&self.shell);
        let scanner = Arc::clone(&self.scanner);

        Box::pin(async move {
            let Some(entry) = entry else {
                // Project not registered — fall back to payload-based result.
                tracing::info!(
                    project = %project,
                    "project not in registry, falling back to payload"
                );
                return Ok(emit_payload_result(
                    project,
                    throttle,
                    &payload_cve,
                    payload_vulnerable,
                    payload_dirty,
                    None,
                ));
            };

            let path = std::path::PathBuf::from(&entry.path);

            // Save original branch so we can restore it after scanning.
            let branch_result = shell
                .run(&path, "git", &["rev-parse", "--abbrev-ref", "HEAD"], None, None)
                .await;

            let original_branch = match branch_result {
                Ok(r) => r.stdout.trim().to_string(),
                Err(e) => {
                    // Cannot determine current branch (no git repo, etc.) — fall back.
                    tracing::warn!(
                        project = %project,
                        error = %e,
                        "failed to determine current branch, falling back to payload"
                    );
                    return Ok(emit_payload_result(
                        project,
                        throttle,
                        &payload_cve,
                        payload_vulnerable,
                        payload_dirty,
                        None,
                    ));
                }
            };

            perform_tag_checkout_and_scan(
                &path,
                &entry.stack,
                &entry.audit_exceptions,
                &original_branch,
                &project,
                throttle,
                PayloadFallback {
                    cve: payload_cve,
                    vulnerable: payload_vulnerable,
                    dirty: payload_dirty,
                },
                ScanGateways {
                    shell: shell.as_ref(),
                    scanner: scanner.as_ref(),
                },
            )
            .await
        })
    }
}

impl TaskBlock for AuditReleaseTag {
    task_block_meta! {
        name: "Audit Release Tag",
        kind: Observer,
        sinks_on: [VulnerabilityDetected, ProjectChangesPushed],
    }

    fn execute(&self, trigger: &Event) -> foundry_sdk::task_block::BlockFuture<'_> {
        if trigger.event_type == EventType::ProjectChangesPushed {
            self.audit_after_push(trigger)
        } else {
            self.audit_after_vulnerability_detected(trigger)
        }
    }
}

struct PayloadFallback {
    cve: String,
    vulnerable: bool,
    dirty: Option<bool>,
}

struct ScanGateways<'a> {
    shell: &'a dyn ShellGateway,
    scanner: &'a dyn ScannerGateway,
}

/// Restores the working tree to `original_branch` after a tag checkout.
///
/// This is the single source of truth for the three-layer git branch-recovery
/// strategy used by [`perform_tag_checkout_and_scan`]:
///
/// 1. Try `git checkout <original_branch>` (nominal path).
/// 2. On failure, fall back to `git checkout -` (previous HEAD shorthand).
/// 3. Always run `git checkout HEAD` as a last-resort detach-guard.
///
/// All operations are best-effort: the caller has already collected its scan
/// result and any failure here is non-fatal, but this is a rollback path, so
/// a failure to restore the branch is exactly the thing an operator most
/// needs to see in logs — it is recorded via `tracing::warn!`, never silently
/// discarded.
async fn restore_original_branch(
    shell: &dyn ShellGateway,
    path: &std::path::Path,
    original_branch: &str,
) {
    let cleanup1 = shell.run(path, "git", &["checkout", original_branch], None, None).await;
    if cleanup1.is_err() {
        // Best-effort: fall back to the previous-HEAD shorthand when the
        // named-branch checkout above failed; a failure here still leaves
        // the last-resort detach-guard below to run.
        if let Err(e) = shell.run(path, "git", &["checkout", "-"], None, None).await {
            tracing::warn!(error = %e, "failed to restore original branch via 'checkout -'");
        }
    }
    // Best-effort: last-resort detach-guard so the working tree is never left
    // mid-checkout; a failure here means the tree may still be on the tag.
    if let Err(e) = shell.run(path, "git", &["checkout", "HEAD"], None, None).await {
        tracing::warn!(error = %e, "failed to restore original branch via 'checkout HEAD'");
    }
}

/// Fetch remote tags (best-effort) and resolve the latest local release tag
/// by version-aware sort.
///
/// A failed `git tag` listing must not silently read as "no release tag
/// exists" — that would flip the audit verdict — so it is recorded via the
/// same `scan_error` Record channel the checkout-failure branch uses, and
/// returned as `Err` carrying the already-built early-return result.
async fn find_latest_release_tag(
    path: &std::path::Path,
    shell: &dyn ShellGateway,
    original_branch: &str,
    project: &str,
    throttle: foundry_sdk::throttle::Throttle,
    fallback: &PayloadFallback,
) -> Result<Option<String>, TaskBlockResult> {
    // Best-effort: don't abort the audit if the remote is unreachable — fall
    // back to whatever tags already exist locally, but record the fault.
    if let Err(e) = shell.run(path, "git", &["fetch", "--tags"], None, None).await {
        tracing::warn!(error = %e, "failed to fetch tags; falling back to local tags");
    }

    match shell.run(path, "git", &["tag", "--sort=-v:refname"], None, None).await {
        Ok(r) => Ok(r.stdout.lines().next().map(ToString::to_string)),
        Err(e) => {
            tracing::warn!(project = %project, error = %e, "git tag listing failed");
            restore_original_branch(shell, path, original_branch).await;
            Err(emit_payload_result(
                project.to_string(),
                throttle,
                &fallback.cve,
                fallback.vulnerable,
                fallback.dirty,
                Some(format!("git tag listing failed: {e}")),
            ))
        }
    }
}

/// Checks out the latest release tag, runs the scanner, restores the original
/// branch, and returns a `TaskBlockResult` with a `ReleaseTagAudited` event.
///
/// Falls back to the payload values when no release tags exist or when the
/// scanner cannot run.
#[allow(
    clippy::too_many_arguments,
    reason = "one call site; the arguments are the audit context"
)]
async fn perform_tag_checkout_and_scan(
    path: &std::path::Path,
    stack: &foundry_sdk::registry::Stack,
    audit_exceptions: &[String],
    original_branch: &str,
    project: &str,
    throttle: foundry_sdk::throttle::Throttle,
    fallback: PayloadFallback,
    gateways: ScanGateways<'_>,
) -> anyhow::Result<TaskBlockResult> {
    let ScanGateways { shell, scanner } = gateways;

    let latest_tag =
        match find_latest_release_tag(path, shell, original_branch, project, throttle, &fallback)
            .await
        {
            Ok(tag) => tag,
            Err(result) => return Ok(result),
        };

    let vulnerabilities = if let Some(ref tag) = latest_tag {
        // Check out the release tag.
        let checkout_result = shell.run(path, "git", &["checkout", tag], None, None).await;
        let checkout_success = checkout_result.as_ref().is_ok_and(|r| r.success);
        let checkout_stderr = match &checkout_result {
            Ok(r) => r.stderr.clone(),
            Err(e) => e.to_string(),
        };
        if !checkout_success {
            tracing::warn!(
                project = %project,
                tag = %tag,
                stderr = %checkout_stderr,
                "git checkout tag failed"
            );
            // Run cleanup even though we may not have moved.
            restore_original_branch(shell, path, original_branch).await;
            return Ok(emit_payload_result(
                project.to_string(),
                throttle,
                &fallback.cve,
                fallback.vulnerable,
                fallback.dirty,
                Some(format!("git checkout {tag} failed: {checkout_stderr}")),
            ));
        }

        // Run the audit scanner.
        let audit = scanner.run_audit(path, stack).await;

        // Always restore the original branch after scanning.
        restore_original_branch(shell, path, original_branch).await;

        match crate::scanner::audit_outcome(audit) {
            Err(msg) => {
                tracing::warn!(
                    project = %project,
                    error = %msg,
                    "release tag scanner failed"
                );
                return Ok(emit_payload_result(
                    project.to_string(),
                    throttle,
                    &fallback.cve,
                    fallback.vulnerable,
                    fallback.dirty,
                    Some(msg),
                ));
            }
            Ok(result) => live_findings(project, path, &result, audit_exceptions),
        }
    } else {
        tracing::info!(project = %project, "no release tags found, falling back to payload");
        return Ok(emit_payload_result(
            project.to_string(),
            throttle,
            &fallback.cve,
            fallback.vulnerable,
            fallback.dirty,
            None,
        ));
    }; // vulnerabilities assigned above

    let vulnerable = !vulnerabilities.is_empty();
    // Use the first CVE ID from the scan result, or the payload CVE as fallback.
    let cve = vulnerabilities
        .first()
        .and_then(|v| v.cve.clone())
        .unwrap_or_else(|| fallback.cve.clone());

    tracing::info!(%cve, %vulnerable, "audited release tag");

    #[allow(
        clippy::expect_used,
        reason = "ReleaseTagAuditedPayload is infallibly serializable (Payload Conventions, AGENTS.md)"
    )]
    let event_payload = Event::serialize_payload(&ReleaseTagAuditedPayload {
        project: project.to_string(),
        cve: cve.clone(),
        tag: String::new(),
        vulnerable,
        dirty: fallback.dirty,
        scan_error: None,
    })
    .expect("ReleaseTagAuditedPayload is infallibly serializable");

    Ok(single_event_result(
        format!("Release tag audited: {cve} vulnerable={vulnerable}"),
        EventType::ReleaseTagAudited,
        project.to_string(),
        throttle,
        event_payload,
    ))
}

/// Build a `TaskBlockResult` that forwards the payload-based vulnerability
/// state without performing any real git operations.
///
/// When `scan_error` is `Some`, the caller knows the scan did not run;
/// `vulnerable` is the upstream value rather than a fresh scan result.
fn emit_payload_result(
    project: String,
    throttle: foundry_sdk::throttle::Throttle,
    cve: &str,
    vulnerable: bool,
    dirty: Option<bool>,
    scan_error: Option<String>,
) -> TaskBlockResult {
    tracing::info!(%cve, %vulnerable, "audited release tag");
    let summary = match &scan_error {
        Some(err) => format!("Release tag audit: scanner failed: {err}"),
        None => format!("Release tag audited: {cve} vulnerable={vulnerable}"),
    };
    let failed = scan_error.is_some();
    #[allow(
        clippy::expect_used,
        reason = "ReleaseTagAuditedPayload is infallibly serializable (Payload Conventions, AGENTS.md)"
    )]
    let event_payload = Event::serialize_payload(&ReleaseTagAuditedPayload {
        project: project.clone(),
        cve: cve.to_string(),
        tag: String::new(),
        vulnerable,
        dirty,
        scan_error,
    })
    .expect("ReleaseTagAuditedPayload is infallibly serializable");
    let mut result = single_event_result(
        summary,
        EventType::ReleaseTagAudited,
        project,
        throttle,
        event_payload,
    );
    // Not ok when the scan did not run: it must never read as success.
    result.success = !failed;
    result
}

/// The findings in `result` the project has not accepted. The allowlist is
/// read from the working branch (restored after the tag scan): the current
/// acceptance record is the policy.
fn live_findings(
    project: &str,
    path: &std::path::Path,
    result: &crate::scanner::AuditResult,
    audit_exceptions: &[String],
) -> Vec<crate::scanner::Vulnerability> {
    let allowlist = crate::scanner::read_allowlist_or_empty(project, path);
    crate::scanner::triage_findings(
        result,
        audit_exceptions,
        &allowlist,
        foundry_sdk::time::local_today(),
    )
    .live
    .into_iter()
    .cloned()
    .collect()
}

/// `"; N finding(s) below the project's CVSS threshold not counted"`, or empty.
pub(super) fn below_threshold_note(below_threshold: u32) -> String {
    if below_threshold == 0 {
        String::new()
    } else {
        format!("; {below_threshold} finding(s) below the project's CVSS threshold not counted")
    }
}

#[cfg(test)]
mod tests {
    use foundry_sdk::event::EventType;

    use crate::gateway::fakes::{FakeScannerGateway, FakeShellGateway};
    use crate::scanner::Vulnerability;
    use crate::shell::CommandResult;

    use super::super::test_helpers;
    use super::*;

    fn audited_project_entry(name: &str, path: &str) -> foundry_sdk::registry::ProjectEntry {
        let mut entry = test_helpers::project_entry(name, path);
        entry.actions.audit = true;
        entry
    }

    // -- sinks_on --

    #[test]
    fn sinks_on_includes_vulnerability_detected_and_project_changes_pushed() {
        let block = AuditReleaseTag::new();
        let sinks = block.sinks_on();
        assert!(sinks.contains(&EventType::VulnerabilityDetected));
        assert!(sinks.contains(&EventType::ProjectChangesPushed));
    }

    // -- VulnerabilityDetected path: project not in registry --

    #[tokio::test]
    async fn vulnerability_detected_path_emits_release_tag_audited() {
        let block = AuditReleaseTag::new();
        let trigger = test_helpers::make_trigger(
            EventType::VulnerabilityDetected,
            "test-project",
            serde_json::json!({"cve": "CVE-2026-1234", "vulnerable": true, "dirty": true}),
        );
        let result = block.execute(&trigger).await.unwrap();
        assert!(result.success);
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].event_type, EventType::ReleaseTagAudited);
        assert_eq!(result.events[0].payload["cve"], "CVE-2026-1234");
        assert_eq!(result.events[0].payload["vulnerable"], true);
        assert_eq!(result.events[0].payload["dirty"], true);
    }

    #[tokio::test]
    async fn vulnerability_detected_path_not_vulnerable() {
        let block = AuditReleaseTag::new();
        let trigger = test_helpers::make_trigger(
            EventType::VulnerabilityDetected,
            "test-project",
            serde_json::json!({"cve": "CVE-2026-9999", "vulnerable": false}),
        );
        let result = block.execute(&trigger).await.unwrap();
        assert!(result.success);
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].payload["vulnerable"], false);
    }

    // -- VulnerabilityDetected path: project in registry, no tags --

    #[tokio::test]
    async fn tag_scan_no_tags_falls_back_to_payload() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let registry = test_helpers::registry_with_entry(audited_project_entry(
            "test-project",
            dir.path().to_str().unwrap(),
        ));

        // rev-parse returns "main"; fetch --tags succeeds; tag list is empty.
        let shell = FakeShellGateway::sequence(vec![
            CommandResult {
                stdout: "main\n".to_string(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
            },
            CommandResult {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
            },
            CommandResult {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
            }, // empty tag list
        ]);
        let scanner = FakeScannerGateway::clean();
        let block = AuditReleaseTag::with_gateways(registry, shell, scanner);

        let trigger = test_helpers::make_trigger(
            EventType::VulnerabilityDetected,
            "test-project",
            serde_json::json!({"cve": "CVE-2026-1234", "vulnerable": true, "dirty": true}),
        );
        let result = block.execute(&trigger).await.unwrap();

        assert!(result.success);
        assert_eq!(result.events.len(), 1);
        // Falls back to payload values
        assert_eq!(result.events[0].payload["cve"], "CVE-2026-1234");
        assert_eq!(result.events[0].payload["vulnerable"], true);
    }

    // -- VulnerabilityDetected path: project in registry, with tags, vulnerabilities found --

    #[tokio::test]
    async fn tag_scan_with_vulnerabilities_emits_vulnerable_true() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let registry = test_helpers::registry_with_entry(audited_project_entry(
            "test-project",
            dir.path().to_str().unwrap(),
        ));

        // Sequence: rev-parse → fetch --tags → tag list → checkout → cleanup restore
        let shell = FakeShellGateway::sequence(vec![
            CommandResult {
                stdout: "main\n".to_string(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
            },
            CommandResult {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
            },
            CommandResult {
                stdout: "v1.0.0\n".to_string(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
            },
            CommandResult {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
            }, // checkout tag
            CommandResult {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
            }, // restore branch
            CommandResult {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
            }, // checkout HEAD
        ]);
        let scanner = FakeScannerGateway::with_vulnerabilities(vec![Vulnerability {
            cve: Some("CVE-2026-9999".to_string()),
            severity: Some("high".to_string()),
            package: "bad-crate".to_string(),
            version: None,
            fix_version: None,
            fix_package: None,
            aliases: Vec::new(),
            fix_available: false,
            fix_is_major: false,
            vulnerable_range: None,
        }]);
        let block = AuditReleaseTag::with_gateways(registry, shell, scanner);

        let trigger = test_helpers::make_trigger(
            EventType::VulnerabilityDetected,
            "test-project",
            serde_json::json!({"cve": "CVE-2026-9999", "vulnerable": true, "dirty": true}),
        );
        let result = block.execute(&trigger).await.unwrap();

        assert!(result.success);
        assert_eq!(result.events[0].event_type, EventType::ReleaseTagAudited);
        assert_eq!(result.events[0].payload["vulnerable"], true);
        assert_eq!(result.events[0].payload["cve"], "CVE-2026-9999");
    }

    /// Fails `fetch --tags` and every checkout-based rollback command with a
    /// real `Err` (spawn failure), delegating everything else to `inner`.
    /// Used to exercise the best-effort log paths in
    /// `perform_tag_checkout_and_scan` / `restore_original_branch` without
    /// changing the overall block outcome.
    struct FailingCleanupShellGateway {
        inner: std::sync::Arc<FakeShellGateway>,
    }

    impl ShellGateway for FailingCleanupShellGateway {
        fn run<'a>(
            &'a self,
            working_dir: &'a std::path::Path,
            command: &'a str,
            args: &'a [&'a str],
            env: Option<&'a [(String, String)]>,
            timeout: Option<std::time::Duration>,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = anyhow::Result<CommandResult>> + Send + 'a>,
        > {
            let fails = (args.first() == Some(&"fetch") && args.get(1) == Some(&"--tags"))
                || args.first() == Some(&"checkout");
            if fails {
                return Box::pin(async move { Err(anyhow::anyhow!("simulated spawn failure")) });
            }
            self.inner.run(working_dir, command, args, env, timeout)
        }
    }

    #[tokio::test]
    async fn tag_scan_cleanup_failures_are_logged_but_do_not_fail_the_audit() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let registry = test_helpers::registry_with_entry(audited_project_entry(
            "test-project",
            dir.path().to_str().unwrap(),
        ));

        // Sequence: rev-parse (original branch). Fetch and every checkout
        // (tag, restore, HEAD) fail via FailingCleanupShellGateway.
        let inner = FakeShellGateway::sequence(vec![
            CommandResult {
                stdout: "main\n".to_string(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
            },
            CommandResult {
                stdout: "v1.0.0\n".to_string(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
            },
        ]);
        let shell = std::sync::Arc::new(FailingCleanupShellGateway { inner });
        let scanner = FakeScannerGateway::clean();
        let block = AuditReleaseTag::with_gateways(registry, shell, scanner);

        let trigger = test_helpers::make_trigger(
            EventType::VulnerabilityDetected,
            "test-project",
            serde_json::json!({"cve": "CVE-2026-9999", "vulnerable": true, "dirty": true}),
        );
        let result = block.execute(&trigger).await.unwrap();

        // Every checkout fails here, including the tag checkout, so no scan
        // ran: that is a scanner failure (not ok), and the event still flows.
        assert!(!result.success, "a scan that did not run is not ok");
        assert_eq!(result.events[0].event_type, EventType::ReleaseTagAudited);
        assert!(result.events[0].payload["scan_error"].is_string());
    }

    /// Fails only `git tag --sort=-v:refname` with a real `Err` (spawn
    /// failure), delegating everything else to `inner`. Used to exercise the
    /// Record-disposition path when tag listing itself fails, distinct from
    /// `FailingCleanupShellGateway` which fails fetch/checkout instead.
    struct FailingTagListShellGateway {
        inner: std::sync::Arc<FakeShellGateway>,
    }

    impl ShellGateway for FailingTagListShellGateway {
        fn run<'a>(
            &'a self,
            working_dir: &'a std::path::Path,
            command: &'a str,
            args: &'a [&'a str],
            env: Option<&'a [(String, String)]>,
            timeout: Option<std::time::Duration>,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = anyhow::Result<CommandResult>> + Send + 'a>,
        > {
            let fails = args.first() == Some(&"tag") && args.get(1) == Some(&"--sort=-v:refname");
            if fails {
                return Box::pin(async move { Err(anyhow::anyhow!("simulated tag list failure")) });
            }
            self.inner.run(working_dir, command, args, env, timeout)
        }
    }

    #[tokio::test]
    async fn records_scan_error_when_tag_listing_fails() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let registry = test_helpers::registry_with_entry(audited_project_entry(
            "test-project",
            dir.path().to_str().unwrap(),
        ));

        // Sequence: rev-parse (original branch), fetch --tags succeeds. The
        // tag-list call itself is intercepted and fails before reaching this
        // sequence.
        let inner = FakeShellGateway::sequence(vec![
            CommandResult {
                stdout: "main\n".to_string(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
            },
            CommandResult {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
            },
        ]);
        let shell = std::sync::Arc::new(FailingTagListShellGateway { inner });
        let scanner = FakeScannerGateway::clean();
        let block = AuditReleaseTag::with_gateways(registry, shell, scanner);

        let trigger = test_helpers::make_trigger(
            EventType::VulnerabilityDetected,
            "test-project",
            serde_json::json!({"cve": "CVE-2026-1234", "vulnerable": true, "dirty": true}),
        );
        let result = block.execute(&trigger).await.unwrap();

        assert!(!result.success, "a scan that did not run is not ok");
        assert_eq!(result.events.len(), 1);
        let emitted = &result.events[0];
        assert_eq!(emitted.event_type, EventType::ReleaseTagAudited);
        assert!(
            emitted.payload["scan_error"].as_str().is_some(),
            "scan_error must be set when tag listing fails"
        );
        assert!(
            emitted.payload["scan_error"]
                .as_str()
                .unwrap()
                .contains("git tag listing failed"),
            "scan_error should name the tag-listing failure"
        );
        // Must not be misreported as a clean "no release tag exists" result:
        // the payload-fallback CVE/vulnerable values must still be forwarded.
        assert_eq!(emitted.payload["cve"], "CVE-2026-1234");
        assert_eq!(emitted.payload["vulnerable"], true);
    }

    // -- ProjectChangesPushed path --

    #[tokio::test]
    async fn project_changes_pushed_project_not_in_registry_emits_nothing() {
        let block = AuditReleaseTag::new(); // empty registry
        let trigger = test_helpers::make_trigger(
            EventType::ProjectChangesPushed,
            "test-project",
            serde_json::json!({"cve": "CVE-2026-1234"}),
        );
        let result = block.execute(&trigger).await.unwrap();
        assert!(result.success);
        assert!(result.events.is_empty(), "expected no events when project not in registry");
    }

    #[tokio::test]
    async fn project_changes_pushed_known_clean_project_emits_clean_audit() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let registry = test_helpers::registry_with_entry(audited_project_entry(
            "test-project",
            dir.path().to_str().unwrap(),
        ));
        let scanner = FakeScannerGateway::clean();
        let block = AuditReleaseTag::with_gateways(registry, FakeShellGateway::success(), scanner);

        let trigger = test_helpers::make_trigger(
            EventType::ProjectChangesPushed,
            "test-project",
            serde_json::json!({"cve": "CVE-2026-1234"}),
        );
        let result = block.execute(&trigger).await.unwrap();

        assert!(result.success);
        assert_eq!(result.events.len(), 1);
        let emitted = &result.events[0];
        assert_eq!(emitted.event_type, EventType::ReleaseTagAudited);
        assert_eq!(emitted.payload["vulnerable"], false);
        assert_eq!(emitted.payload["dirty"], false);
    }

    #[tokio::test]
    async fn project_changes_pushed_scanner_error_emits_scan_error() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let registry = test_helpers::registry_with_entry(audited_project_entry(
            "test-project",
            dir.path().to_str().unwrap(),
        ));
        let scanner = FakeScannerGateway::with_error("audit tool not installed");
        let block = AuditReleaseTag::with_gateways(registry, FakeShellGateway::success(), scanner);

        let trigger = test_helpers::make_trigger(
            EventType::ProjectChangesPushed,
            "test-project",
            serde_json::json!({"cve": "CVE-2026-1234"}),
        );
        let result = block.execute(&trigger).await.unwrap();

        assert!(!result.success, "scanner failure is not ok");
        assert_eq!(result.events.len(), 1);
        let emitted = &result.events[0];
        assert_eq!(emitted.event_type, EventType::ReleaseTagAudited);
        assert_eq!(emitted.payload["vulnerable"], false);
        assert_eq!(emitted.payload["dirty"], false);
        assert!(
            emitted.payload["scan_error"].as_str().is_some(),
            "scan_error must be set when scanner fails"
        );
        assert!(
            emitted.payload["scan_error"]
                .as_str()
                .unwrap()
                .contains("audit tool not installed"),
            "scan_error should contain the error message"
        );
    }

    struct UnexpectedScanner;

    impl ScannerGateway for UnexpectedScanner {
        fn run_audit<'a>(
            &'a self,
            _path: &'a std::path::Path,
            _stack: &'a foundry_sdk::registry::Stack,
        ) -> Pin<
            Box<
                dyn std::future::Future<Output = anyhow::Result<crate::scanner::AuditResult>>
                    + Send
                    + 'a,
            >,
        > {
            panic!("disabled post-push audit must not invoke the scanner")
        }
    }

    #[tokio::test]
    async fn disabled_post_push_audit_skips_without_claiming_a_scan() {
        let mut entry = audited_project_entry("swift-lib", "/unused");
        entry.stack = foundry_sdk::registry::Stack::Swift;
        entry.actions.audit = false;
        let shell = FakeShellGateway::success();
        let block = AuditReleaseTag::with_gateways(
            test_helpers::registry_with_entry(entry),
            Arc::clone(&shell) as _,
            Arc::new(UnexpectedScanner),
        );
        let trigger = test_helpers::make_trigger(
            EventType::ProjectChangesPushed,
            "swift-lib",
            serde_json::json!({"cve": "none"}),
        );
        let result = block.execute(&trigger).await.unwrap();
        assert!(result.success);
        assert!(result.events.is_empty(), "a skipped audit is not a clean scan");
        assert!(result.summary.contains("disabled"));
        assert!(shell.invocations().is_empty());
    }

    #[tokio::test]
    async fn post_push_scanner_failure_is_not_ok() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let registry = test_helpers::registry_with_entry(audited_project_entry(
            "coach_phoenix",
            dir.path().to_str().unwrap(),
        ));
        let scanner =
            FakeScannerGateway::with_error("generic audit JSON: expected top-level array");
        let block = AuditReleaseTag::with_gateways(registry, FakeShellGateway::success(), scanner);
        let trigger = test_helpers::make_trigger(
            EventType::ProjectChangesPushed,
            "coach_phoenix",
            serde_json::json!({"cve": "none"}),
        );

        let result = block.execute(&trigger).await.unwrap();

        assert!(!result.success, "a scan that did not run must not read as success");
        assert!(result.summary.contains("scanner failed"), "{}", result.summary);
        assert_eq!(result.events.len(), 1, "the event still flows to the summary");
    }

    #[tokio::test]
    async fn post_push_audit_accepts_allowlisted_advisory_by_alias() {
        // researcher-cli and zk-chat on 2026-09-25: flagged vulnerable for
        // PYSEC-2026-311 although the allowlist accepted its CVE alias.
        let dir = foundry_sdk::test_support::MemoryDir::new();
        foundry_sdk::files::write(
            dir.path().join(".supply-chain-allow.json"),
            r#"{"version": 1, "allowed": [{"cve": "CVE-2026-45829", "reason": "chromadb path not exposed", "expires": "2099-12-24"}]}"#,
        )
        .unwrap();
        let registry = test_helpers::registry_with_entry(audited_project_entry(
            "zk-chat",
            dir.path().to_str().unwrap(),
        ));
        let scanner = FakeScannerGateway::with_vulnerabilities(vec![Vulnerability {
            cve: Some("PYSEC-2026-311".to_string()),
            severity: None,
            package: "chromadb".to_string(),
            version: Some("1.5.9".to_string()),
            fix_version: None,
            fix_package: None,
            aliases: vec![
                "CVE-2026-45829".to_string(),
                "GHSA-f4j7-r4q5-qw2c".to_string(),
            ],
            fix_available: false,
            fix_is_major: false,
            vulnerable_range: None,
        }]);
        let block = AuditReleaseTag::with_gateways(registry, FakeShellGateway::success(), scanner);
        let trigger = test_helpers::make_trigger(
            EventType::ProjectChangesPushed,
            "zk-chat",
            serde_json::json!({"cve": "none"}),
        );

        let result = block.execute(&trigger).await.unwrap();

        assert!(result.success);
        assert_eq!(result.events[0].payload["vulnerable"], false);
        assert!(
            result
                .summary
                .contains("vulnerable=false; accepted: PYSEC-2026-311 (allowlist)"),
            "{}",
            result.summary
        );
    }

    #[tokio::test]
    async fn post_push_audit_resurfaces_a_lapsed_acceptance() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        foundry_sdk::files::write(
            dir.path().join(".supply-chain-allow.json"),
            r#"{"version": 1, "allowed": [{"cve": "CVE-2026-45829", "reason": "r", "expires": "2020-01-01"}]}"#,
        )
        .unwrap();
        let registry = test_helpers::registry_with_entry(audited_project_entry(
            "zk-chat",
            dir.path().to_str().unwrap(),
        ));
        let scanner = FakeScannerGateway::with_vulnerabilities(vec![Vulnerability {
            cve: Some("CVE-2026-45829".to_string()),
            severity: None,
            package: "chromadb".to_string(),
            version: None,
            fix_version: None,
            fix_package: None,
            aliases: Vec::new(),
            fix_available: false,
            fix_is_major: false,
            vulnerable_range: None,
        }]);
        let block = AuditReleaseTag::with_gateways(registry, FakeShellGateway::success(), scanner);
        let trigger = test_helpers::make_trigger(
            EventType::ProjectChangesPushed,
            "zk-chat",
            serde_json::json!({"cve": "none"}),
        );

        let result = block.execute(&trigger).await.unwrap();

        assert_eq!(result.events[0].payload["vulnerable"], true);
        assert!(result.summary.contains("lapsed acceptance"), "{}", result.summary);
    }

    // -- VulnerabilityDetected path: git checkout failure --

    #[tokio::test]
    async fn tag_scan_checkout_failure_does_not_scan_and_reports_scan_error() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let registry = test_helpers::registry_with_entry(audited_project_entry(
            "test-project",
            dir.path().to_str().unwrap(),
        ));

        // Sequence: rev-parse → fetch → tag list ("v1.0.0") → checkout tag (FAIL) →
        //           cleanup checkout_original → cleanup checkout HEAD
        let shell = FakeShellGateway::sequence(vec![
            CommandResult {
                // rev-parse
                stdout: "main\n".to_string(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
            },
            CommandResult {
                // fetch --tags
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
            },
            CommandResult {
                // tag list
                stdout: "v1.0.0\n".to_string(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
            },
            CommandResult {
                // checkout v1.0.0 — FAIL
                stdout: String::new(),
                stderr: "pathspec 'v1.0.0' did not match any file".to_string(),
                exit_code: 1,
                success: false,
            },
            CommandResult {
                // cleanup: checkout main
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
            },
            CommandResult {
                // cleanup: checkout HEAD
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
            },
        ]);
        // Scanner must NOT be called when checkout fails.
        let scanner = FakeScannerGateway::clean();
        let block = AuditReleaseTag::with_gateways(registry, shell, scanner);

        let trigger = test_helpers::make_trigger(
            EventType::VulnerabilityDetected,
            "test-project",
            serde_json::json!({"cve": "CVE-2026-1234", "vulnerable": true, "dirty": true}),
        );
        let result = block.execute(&trigger).await.unwrap();

        assert!(!result.success, "a scan that did not run is not ok");
        assert_eq!(result.events.len(), 1);
        let emitted = &result.events[0];
        assert_eq!(emitted.event_type, EventType::ReleaseTagAudited);
        // Upstream payload values are forwarded.
        assert_eq!(emitted.payload["cve"], "CVE-2026-1234");
        assert_eq!(emitted.payload["vulnerable"], true);
        // scan_error must be set.
        assert!(
            emitted.payload["scan_error"].as_str().is_some(),
            "scan_error must be set on checkout failure"
        );
        assert!(
            emitted.payload["scan_error"]
                .as_str()
                .unwrap()
                .contains("git checkout v1.0.0 failed"),
            "scan_error should mention the checkout failure"
        );
    }

    // -- VulnerabilityDetected path: scanner errors after successful checkout --

    #[tokio::test]
    async fn tag_scan_scanner_error_falls_back_to_payload_with_scan_error() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let registry = test_helpers::registry_with_entry(audited_project_entry(
            "test-project",
            dir.path().to_str().unwrap(),
        ));

        let shell = FakeShellGateway::sequence(vec![
            CommandResult {
                stdout: "main\n".to_string(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
            },
            CommandResult {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
            },
            CommandResult {
                stdout: "v1.0.0\n".to_string(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
            },
            CommandResult {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
            }, // checkout tag
            CommandResult {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
            }, // restore branch
            CommandResult {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
            }, // checkout HEAD
        ]);
        // Scanner returns a tool-level error (e.g. not installed).
        let scanner = FakeScannerGateway::with_error("cargo audit not found");
        let block = AuditReleaseTag::with_gateways(registry, shell, scanner);

        let trigger = test_helpers::make_trigger(
            EventType::VulnerabilityDetected,
            "test-project",
            serde_json::json!({"cve": "CVE-2026-9999", "vulnerable": true, "dirty": false}),
        );
        let result = block.execute(&trigger).await.unwrap();

        assert!(!result.success, "a scan that did not run is not ok");
        assert_eq!(result.events.len(), 1);
        let emitted = &result.events[0];
        assert_eq!(emitted.event_type, EventType::ReleaseTagAudited);
        // Upstream payload values are preserved.
        assert_eq!(emitted.payload["cve"], "CVE-2026-9999");
        assert_eq!(emitted.payload["vulnerable"], true);
        assert!(
            emitted.payload["scan_error"].as_str().is_some(),
            "scan_error must be set when scanner has tool error"
        );
        assert!(
            emitted.payload["scan_error"]
                .as_str()
                .unwrap()
                .contains("cargo audit not found"),
        );
    }

    #[tokio::test]
    async fn tag_scan_scanner_gateway_failure_falls_back_to_payload_with_scan_error() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let registry = test_helpers::registry_with_entry(audited_project_entry(
            "test-project",
            dir.path().to_str().unwrap(),
        ));

        let shell = FakeShellGateway::sequence(vec![
            CommandResult {
                stdout: "main\n".to_string(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
            },
            CommandResult {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
            },
            CommandResult {
                stdout: "v1.0.0\n".to_string(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
            },
            CommandResult {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
            }, // checkout tag
            CommandResult {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
            }, // restore branch
            CommandResult {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
                success: true,
            }, // checkout HEAD
        ]);
        // Scanner gateway itself returns an Err (e.g. I/O failure).
        let scanner = FakeScannerGateway::gateway_error("I/O error spawning audit tool");
        let block = AuditReleaseTag::with_gateways(registry, shell, scanner);

        let trigger = test_helpers::make_trigger(
            EventType::VulnerabilityDetected,
            "test-project",
            serde_json::json!({"cve": "CVE-2026-9999", "vulnerable": true, "dirty": false}),
        );
        let result = block.execute(&trigger).await.unwrap();

        assert!(!result.success, "a scan that did not run is not ok");
        assert_eq!(result.events.len(), 1);
        let emitted = &result.events[0];
        assert_eq!(emitted.event_type, EventType::ReleaseTagAudited);
        // Upstream payload values are preserved.
        assert_eq!(emitted.payload["cve"], "CVE-2026-9999");
        assert_eq!(emitted.payload["vulnerable"], true);
        assert!(
            emitted.payload["scan_error"].as_str().is_some(),
            "scan_error must be set when gateway returns Err"
        );
        assert!(
            emitted.payload["scan_error"]
                .as_str()
                .unwrap()
                .contains("I/O error spawning audit tool"),
        );
    }
}
