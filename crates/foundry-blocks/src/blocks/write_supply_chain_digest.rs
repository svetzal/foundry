//! `WriteSupplyChainDigest` — terminal block of the supply-chain formation.
//!
//! Sinks on `SupplyChainRemediated`. Renders a *deterministic* advisory digest
//! (no agent — CVE identifiers must never be paraphrased or hallucinated) and
//! atomically writes it to `{supply_chain_dir}/{YYYY-MM-DD}.md`. On a dry-run
//! firing neither the file is written nor a path returned; the chain still
//! terminates cleanly.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use foundry_sdk::event::{Event, EventType};
use foundry_sdk::payload::{
    ProjectSupplyChainScan, RemediationOutcome, SupplyChainRemediatedPayload,
    SupplyChainScanCompletedPayload,
};
use foundry_sdk::task_block::{BlockKind, TaskBlock, TaskBlockResult};
use foundry_sdk::throttle::Throttle;

/// Writes the rendered supply-chain advisory digest and emits the terminal event.
pub struct WriteSupplyChainDigest {
    supply_chain_dir: PathBuf,
}

impl WriteSupplyChainDigest {
    pub fn new<P: Into<PathBuf>>(supply_chain_dir: P) -> Self {
        Self {
            supply_chain_dir: supply_chain_dir.into(),
        }
    }
}

impl TaskBlock for WriteSupplyChainDigest {
    task_block_meta! {
        name: "Write Supply Chain Digest",
        kind: Observer,
        sinks_on: [SupplyChainRemediated],
    }

    fn execute(&self, trigger: &Event) -> foundry_sdk::task_block::BlockFuture<'_> {
        digest_block_execute!(self, trigger, SupplyChainRemediatedPayload, [supply_chain_dir])
    }
}

fn write(
    project: &str,
    throttle: Throttle,
    scan: &SupplyChainRemediatedPayload,
    dir: &Path,
) -> anyhow::Result<TaskBlockResult> {
    let (date, _) = super::today_dated_path(dir);
    let rendered = render_document(&date, scan);
    super::write_digest_and_emit(
        super::DigestWrite {
            noun: "supply-chain",
            event_type: EventType::SupplyChainScanCompleted,
            project,
            throttle,
            dir,
            rendered: &rendered,
        },
        |success, digest_path| SupplyChainScanCompletedPayload {
            success,
            skipped: false,
            digest_path,
            project_count: scan.project_count,
            finding_count: scan.finding_count,
        },
        || {},
    )
}

/// Render the deterministic advisory digest markdown.
fn render_document(date: &str, scan: &SupplyChainRemediatedPayload) -> String {
    let mut out = String::with_capacity(512);
    wln!(out, "# Supply-Chain Advisory Scan — {date}\n");
    wln!(
        out,
        "_{findings} live finding{fp} across {affected} of {total} project{tp}._\n",
        findings = scan.finding_count,
        fp = super::plural(scan.finding_count),
        affected = scan.affected_project_count,
        total = scan.project_count,
        tp = super::plural(scan.project_count),
    );

    if scan.finding_count == 0 {
        wln!(out, "No live supply-chain advisories. ✅\n");
    } else {
        // Triage split: which findings carry a fix (mechanically auto-fixable)
        // vs need a human exploitability judgement (no fix available).
        wln!(
            out,
            "_Triage: **{fixable} auto-fixable** · **{nofix} policy-call**{remediated}._\n",
            fixable = scan.fixable_count,
            nofix = scan.no_fix_count,
            remediated = if scan.remediated_count > 0 {
                format!(" · {} auto-fixed this run", scan.remediated_count)
            } else {
                String::new()
            },
        );
    }

    // Remediation — only when the auto-fix engine actually ran (gated on).
    render_remediation(&mut out, &scan.outcomes);

    // Live findings — one section per affected project.
    let affected: Vec<&ProjectSupplyChainScan> =
        scan.projects.iter().filter(|p| !p.findings.is_empty()).collect();
    if !affected.is_empty() {
        wln!(out, "## Live findings\n");
        for proj in affected {
            render_project_findings(&mut out, proj);
        }
    }

    // Lapsed acceptances — allowlist entries whose expiry has passed.
    let lapsed: Vec<(&str, &foundry_sdk::payload::SuppressedFinding)> = scan
        .projects
        .iter()
        .flat_map(|p| {
            p.suppressed
                .iter()
                .filter(|s| s.status == "expired")
                .map(move |s| (p.project.as_str(), s))
        })
        .collect();
    if !lapsed.is_empty() {
        wln!(out, "## Lapsed acceptances (now live — re-decide)\n");
        for (project, s) in lapsed {
            wln!(
                out,
                "- **{project}** · `{cve}` — acceptance expired {expired}: {reason}",
                cve = s.cve,
                expired = s.expired_on.as_deref().unwrap_or("?"),
                reason = s.reason,
            );
        }
        out.push('\n');
    }

    // Active acceptances — recorded for transparency, collapsed to a count + list.
    let active: Vec<(&str, &foundry_sdk::payload::SuppressedFinding)> = scan
        .projects
        .iter()
        .flat_map(|p| {
            p.suppressed
                .iter()
                .filter(|s| s.status == "allowlisted")
                .map(move |s| (p.project.as_str(), s))
        })
        .collect();
    if !active.is_empty() {
        wln!(out, "## Accepted (allowlisted)\n");
        for (project, s) in active {
            wln!(out, "- **{project}** · `{cve}`: {reason}", cve = s.cve, reason = s.reason);
        }
        out.push('\n');
    }

    render_unscanned(&mut out, scan);

    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Projects that were not scanned (a failure, reported) and projects with
/// nothing to scan (no dependency manifests; not a failure).
fn render_unscanned(out: &mut String, scan: &SupplyChainRemediatedPayload) {
    // Scan errors — tools unavailable / no lockfile. Reported, never failed.
    let errored: Vec<&ProjectSupplyChainScan> =
        scan.projects.iter().filter(|p| p.scan_error.is_some()).collect();
    if !errored.is_empty() {
        wln!(out, "## Not scanned\n");
        for proj in errored {
            wln!(
                out,
                "- **{project}** ({stack}) — {err}",
                project = proj.project,
                stack = proj.stack,
                err = proj.scan_error.as_deref().unwrap_or("unknown error"),
            );
        }
        out.push('\n');
    }

    // Nothing to audit — not a failure, so not under "Not scanned".
    let empty: Vec<&ProjectSupplyChainScan> =
        scan.projects.iter().filter(|p| p.nothing_to_audit).collect();
    if !empty.is_empty() {
        wln!(out, "## No dependency manifests\n");
        for proj in empty {
            wln!(
                out,
                "- **{project}** ({stack}) — no dependency manifests: nothing to audit",
                project = proj.project,
                stack = proj.stack,
            );
        }
        out.push('\n');
    }
}

/// Render the remediation section — what the auto-fix engine did this run.
/// Nothing is written when remediation is gated off (no outcomes), so the
/// digest is unchanged on the default, classifier-only path.
fn render_remediation(out: &mut String, outcomes: &[RemediationOutcome]) {
    if outcomes.is_empty() {
        return;
    }

    let applied: Vec<&RemediationOutcome> =
        outcomes.iter().filter(|o| o.status == "applied").collect();
    let reverted: Vec<&RemediationOutcome> =
        outcomes.iter().filter(|o| o.status == "rolled_back").collect();
    let unapplied: Vec<&RemediationOutcome> = outcomes
        .iter()
        .filter(|o| matches!(o.status.as_str(), "apply_failed" | "no_fixer" | "skipped"))
        .collect();
    let task_lane: Vec<&RemediationOutcome> =
        outcomes.iter().filter(|o| o.status == "task_lane").collect();

    wln!(out, "## Remediation\n");

    if !applied.is_empty() {
        wln!(out, "**Auto-fixed (verified by gates, committed):**\n");
        for o in &applied {
            wln!(
                out,
                "- **{project}** · `{cve}` — `{package}` → {fix}",
                project = o.project,
                cve = o.cve,
                package = o.package,
                fix = o.fix_version.as_deref().unwrap_or("?"),
            );
        }
        out.push('\n');
    }

    if !reverted.is_empty() {
        wln!(out, "**Reverted (fix broke the gates):**\n");
        for o in &reverted {
            wln!(
                out,
                "- **{project}** · `{cve}` — `{package}`: {detail}",
                project = o.project,
                cve = o.cve,
                package = o.package,
                detail = o.detail.as_deref().unwrap_or("reverted"),
            );
        }
        out.push('\n');
    }

    if !task_lane.is_empty() {
        wln!(out, "**Major upgrades (run each as its own task):**\n");
        for o in &task_lane {
            wln!(
                out,
                "- **{project}** · `{cve}` — `{package}`: {detail}",
                project = o.project,
                cve = o.cve,
                package = o.package,
                detail = o.detail.as_deref().unwrap_or("major upgrade"),
            );
        }
        out.push('\n');
    }

    if !unapplied.is_empty() {
        wln!(out, "**Not auto-fixed (needs attention):**\n");
        for o in &unapplied {
            wln!(
                out,
                "- **{project}** · `{cve}` — `{package}`: {detail}",
                project = o.project,
                cve = o.cve,
                package = o.package,
                detail = o.detail.as_deref().unwrap_or(o.status.as_str()),
            );
        }
        out.push('\n');
    }
}

/// Render one project's live-findings table.
fn render_project_findings(out: &mut String, proj: &ProjectSupplyChainScan) {
    wln!(out, "### {} ({})\n", proj.project, proj.stack);
    wln!(out, "| Advisory | Package | Severity | Version | Fix |");
    wln!(out, "|----------|---------|----------|---------|-----|");
    for f in &proj.findings {
        let mut fix = match (&f.fix_package, &f.fix_version) {
            (Some(package), Some(version)) if package != &f.package => {
                format!("{package}@{version}")
            }
            (_, Some(version)) => version.clone(),
            (_, None) if f.fix_available && f.fix_is_major => {
                "available, major (`npm audit fix --force`)".to_string()
            }
            (_, None) if f.fix_available => "available (`npm audit fix`)".to_string(),
            (_, None) => "policy call".to_string(),
        };
        if f.fix_version.is_some() && f.fix_is_major {
            fix.push_str(" (major)");
        }
        let version = f
            .version
            .clone()
            .or_else(|| f.vulnerable_range.as_ref().map(|r| format!("`{r}`")))
            .unwrap_or_else(|| "—".to_string());
        wln!(
            out,
            "| `{cve}` | {package} | {severity} | {version} | {fix} |",
            cve = f.cve,
            package = f.package,
            severity = f.severity.as_deref().unwrap_or("—"),
            version = version,
            fix = fix,
        );
    }
    out.push('\n');
}

#[cfg(test)]
mod tests {
    use foundry_sdk::files::FileProbe as _;
    use foundry_sdk::payload::{ProjectSupplyChainScan, SupplyChainFinding, SuppressedFinding};

    use super::*;

    fn finding(cve: &str) -> SupplyChainFinding {
        SupplyChainFinding {
            cve: cve.to_string(),
            package: "vulnerable-pkg".to_string(),
            severity: Some("high".to_string()),
            version: Some("0.1.0".to_string()),
            fix_version: Some("0.2.0".to_string()),
            fix_package: None,
            fix_available: false,
            fix_is_major: false,
            vulnerable_range: None,
        }
    }

    fn policy_call_finding(cve: &str) -> SupplyChainFinding {
        SupplyChainFinding {
            fix_version: None,
            ..finding(cve)
        }
    }

    fn project_with_findings(
        name: &str,
        findings: Vec<SupplyChainFinding>,
    ) -> ProjectSupplyChainScan {
        ProjectSupplyChainScan {
            project: name.to_string(),
            stack: "typescript".to_string(),
            findings,
            suppressed: vec![],
            scan_error: None,
            nothing_to_audit: false,
        }
    }

    fn payload(projects: Vec<ProjectSupplyChainScan>) -> SupplyChainRemediatedPayload {
        let finding_count: u64 = projects.iter().map(|p| p.findings.len() as u64).sum();
        let affected = projects.iter().filter(|p| !p.findings.is_empty()).count() as u64;
        let fixable_count: u64 =
            projects.iter().flat_map(|p| &p.findings).filter(|f| f.is_fixable()).count() as u64;
        SupplyChainRemediatedPayload {
            project_count: projects.len() as u64,
            finding_count,
            affected_project_count: affected,
            fixable_count,
            no_fix_count: finding_count - fixable_count,
            remediated_count: 0,
            outcomes: vec![],
            projects,
        }
    }

    fn trigger(p: &SupplyChainRemediatedPayload, throttle: Throttle) -> Event {
        Event::new(
            EventType::SupplyChainRemediated,
            "system".to_string(),
            throttle,
            serde_json::to_value(p).unwrap(),
        )
    }

    fn today_path(dir: &std::path::Path) -> PathBuf {
        super::super::today_dated_path(dir).1
    }

    #[test]
    fn render_clean_scan_says_no_advisories() {
        let p = payload(vec![project_with_findings("alpha", vec![])]);
        let doc = render_document("2026-06-15", &p);
        assert!(doc.starts_with("# Supply-Chain Advisory Scan — 2026-06-15\n"));
        assert!(doc.contains("No live supply-chain advisories"));
        assert!(doc.ends_with('\n'));
    }

    #[test]
    fn render_includes_findings_table_with_cve() {
        let p = payload(vec![project_with_findings(
            "alpha",
            vec![finding("CVE-2026-1234")],
        )]);
        let doc = render_document("2026-06-15", &p);
        assert!(doc.contains("## Live findings"));
        assert!(doc.contains("### alpha (typescript)"));
        assert!(doc.contains("`CVE-2026-1234`"));
        assert!(doc.contains("vulnerable-pkg"));
        assert!(doc.contains("1 live finding "), "singular noun for one finding");
        assert!(
            doc.contains("| Advisory | Package | Severity | Version | Fix |"),
            "fix column header"
        );
        assert!(doc.contains("| 0.2.0 |"), "fixable finding shows its fix version");
    }

    #[test]
    fn render_triage_split_and_policy_call_marker() {
        let p = payload(vec![project_with_findings(
            "alpha",
            vec![finding("CVE-1"), policy_call_finding("CVE-2")],
        )]);
        let doc = render_document("2026-06-15", &p);
        assert!(
            doc.contains("**1 auto-fixable** · **1 policy-call**"),
            "triage line splits fixable from policy-call"
        );
        assert!(doc.contains("| policy call |"), "no-fix finding marked as a policy call");
        assert!(!doc.contains("auto-fixed this run"), "nothing applied by the classifier");
        assert!(!doc.contains("## Remediation"), "no remediation section without outcomes");
    }

    #[test]
    fn render_fix_available_without_a_version_is_not_a_policy_call() {
        let mut available = finding("GHSA-xj6q-8x83-jv6g");
        available.package = "axios".to_string();
        available.fix_available = true;
        available.fix_version = None;
        available.version = None;
        available.vulnerable_range = Some("<1.18.0".to_string());
        let mut major = finding("GHSA-major");
        major.fix_version = None;
        major.fix_available = true;
        major.fix_is_major = true;
        let p = payload(vec![project_with_findings("e2e-uat", vec![available, major])]);

        let doc = render_document("2026-09-26", &p);

        assert!(doc.contains("| `GHSA-xj6q-8x83-jv6g` | axios |"), "{doc}");
        assert!(doc.contains("`<1.18.0` | available (`npm audit fix`) |"), "{doc}");
        assert!(doc.contains("available, major (`npm audit fix --force`)"), "{doc}");
        assert!(!doc.contains("| policy call |"), "{doc}");
        assert_eq!(p.fixable_count, 2);
    }

    #[test]
    fn a_repository_without_manifests_is_its_own_section_not_a_failure() {
        let mut empty = project_with_findings("cloudformation-ort", vec![]);
        empty.nothing_to_audit = true;
        let p = payload(vec![empty]);

        let doc = render_document("2026-09-26", &p);

        assert!(doc.contains("## No dependency manifests"), "{doc}");
        assert!(doc.contains(
            "- **cloudformation-ort** (typescript) — no dependency manifests: nothing to audit"
        ));
        assert!(!doc.contains("## Not scanned"), "{doc}");
    }

    #[test]
    fn render_fix_names_different_upgrade_target() {
        let mut transitive = finding("CVE-1");
        transitive.fix_package = Some("direct-parent".to_string());
        transitive.fix_version = Some("3.2.1".to_string());
        let p = payload(vec![project_with_findings("alpha", vec![transitive])]);

        let doc = render_document("2026-06-15", &p);

        assert!(doc.contains("direct-parent@3.2.1"));
    }

    #[test]
    fn render_remediation_lists_task_lane_majors_with_their_command() {
        let mut p = payload(vec![project_with_findings("alpha", vec![finding("CVE-1")])]);
        p.outcomes = vec![RemediationOutcome {
            project: "alpha".to_string(),
            cve: "CVE-1".to_string(),
            package: "jose".to_string(),
            fix_version: Some("2.0.1".to_string()),
            status: "task_lane".to_string(),
            detail: Some("1.0.0 -> 2.0.1 is a major upgrade; majors go to the task lane: foundry task alpha 'Upgrade jose ...'".to_string()),
        }];

        let doc = render_document("2026-09-25", &p);

        assert!(doc.contains("**Major upgrades (run each as its own task):**"), "{doc}");
        assert!(doc.contains("foundry task alpha 'Upgrade jose ...'"));
        assert!(!doc.contains("**Not auto-fixed"), "a task-lane major is not an apply failure");
    }

    #[test]
    fn render_remediation_section_when_outcomes_present() {
        let mut p = payload(vec![project_with_findings("alpha", vec![finding("CVE-1")])]);
        p.remediated_count = 1;
        p.outcomes = vec![
            RemediationOutcome {
                project: "alpha".to_string(),
                cve: "CVE-1".to_string(),
                package: "vulnerable-pkg".to_string(),
                fix_version: Some("0.2.0".to_string()),
                status: "applied".to_string(),
                detail: Some("verified by gates, committed 0.2.0".to_string()),
            },
            RemediationOutcome {
                project: "beta".to_string(),
                cve: "CVE-2".to_string(),
                package: "pinned-pkg".to_string(),
                fix_version: Some("3.0.0".to_string()),
                status: "apply_failed".to_string(),
                detail: Some("version out of range — override-pin rewrite case".to_string()),
            },
        ];
        let doc = render_document("2026-06-16", &p);
        assert!(doc.contains("## Remediation"));
        assert!(doc.contains("Auto-fixed (verified by gates, committed)"));
        assert!(doc.contains("**alpha** · `CVE-1` — `vulnerable-pkg` → 0.2.0"));
        assert!(doc.contains("Not auto-fixed (needs attention)"));
        assert!(doc.contains("override-pin rewrite case"));
        assert!(doc.contains("1 auto-fixed this run"), "triage line reflects applied count");
    }

    #[test]
    fn render_lapsed_acceptance_section() {
        let mut proj = project_with_findings("alpha", vec![finding("CVE-2026-1234")]);
        proj.suppressed = vec![SuppressedFinding {
            cve: "CVE-2026-1234".to_string(),
            reason: "was dev only".to_string(),
            status: "expired".to_string(),
            expired_on: Some("2020-01-01".to_string()),
        }];
        let p = payload(vec![proj]);
        let doc = render_document("2026-06-15", &p);
        assert!(doc.contains("## Lapsed acceptances"));
        assert!(doc.contains("acceptance expired 2020-01-01"));
    }

    #[test]
    fn render_accepted_and_not_scanned_sections() {
        let accepted = ProjectSupplyChainScan {
            project: "beta".to_string(),
            stack: "python".to_string(),
            findings: vec![],
            suppressed: vec![SuppressedFinding {
                cve: "CVE-1".to_string(),
                reason: "not exploitable".to_string(),
                status: "allowlisted".to_string(),
                expired_on: None,
            }],
            scan_error: None,
            nothing_to_audit: false,
        };
        let errored = ProjectSupplyChainScan {
            project: "gamma".to_string(),
            stack: "rust".to_string(),
            findings: vec![],
            suppressed: vec![],
            scan_error: Some("cargo audit not installed".to_string()),
            nothing_to_audit: false,
        };
        let p = payload(vec![accepted, errored]);
        let doc = render_document("2026-06-15", &p);
        assert!(doc.contains("## Accepted (allowlisted)"));
        assert!(doc.contains("**beta** · `CVE-1`: not exploitable"));
        assert!(doc.contains("## Not scanned"));
        assert!(doc.contains("**gamma** (rust) — cargo audit not installed"));
    }

    #[test]
    fn render_gateway_error_project_is_not_scanned_not_clean() {
        // A project whose gateway call returned `Err` (spawn failure, I/O
        // error) must render under "Not scanned" alongside tool-not-installed
        // errors, and must never be counted among clean scans.
        let gateway_failed = ProjectSupplyChainScan {
            project: "delta".to_string(),
            stack: "rust".to_string(),
            findings: vec![],
            suppressed: vec![],
            scan_error: Some("failed to spawn audit tool".to_string()),
            nothing_to_audit: false,
        };
        let p = payload(vec![gateway_failed]);
        let doc = render_document("2026-06-15", &p);
        assert!(
            doc.contains("## Not scanned"),
            "a gateway failure must render under the scan-errors section, not be silently dropped"
        );
        assert!(doc.contains("**delta** (rust) — failed to spawn audit tool"));
    }

    #[tokio::test]
    async fn dry_run_skips_file_write() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let block = WriteSupplyChainDigest::new(dir.path());
        let p = payload(vec![project_with_findings(
            "alpha",
            vec![finding("CVE-2026-1234")],
        )]);
        let result = block.execute(&trigger(&p, Throttle::DryRun)).await.unwrap();
        let out: SupplyChainScanCompletedPayload = result.events[0].parse_payload().unwrap();
        assert!(out.success);
        assert!(out.digest_path.is_none());
        assert!(!today_path(dir.path()).present(), "dry-run must not write the file");
    }

    #[tokio::test]
    async fn full_throttle_writes_dated_file() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let block = WriteSupplyChainDigest::new(dir.path());
        let p = payload(vec![project_with_findings(
            "alpha",
            vec![finding("CVE-2026-1234")],
        )]);
        let result = block.execute(&trigger(&p, Throttle::Full)).await.unwrap();
        let out: SupplyChainScanCompletedPayload = result.events[0].parse_payload().unwrap();
        assert!(out.success);
        assert_eq!(out.finding_count, 1);
        let expected = today_path(dir.path());
        assert_eq!(out.digest_path.as_deref(), Some(expected.to_string_lossy().as_ref()));
        let contents = foundry_sdk::files::read_to_string(&expected).unwrap();
        assert!(contents.contains("# Supply-Chain Advisory Scan — "));
        assert!(contents.contains("`CVE-2026-1234`"));
    }

    #[tokio::test]
    async fn unwritable_dir_emits_failure() {
        let dir = foundry_sdk::test_support::MemoryDir::new();
        let blocker = dir.path().join("blocker");
        foundry_sdk::files::write(&blocker, b"i am a file").unwrap();
        let unwritable = blocker.join("nested");
        let block = WriteSupplyChainDigest::new(&unwritable);
        let p = payload(vec![project_with_findings("alpha", vec![finding("CVE-1")])]);
        let result = block.execute(&trigger(&p, Throttle::Full)).await.unwrap();
        let out: SupplyChainScanCompletedPayload = result.events[0].parse_payload().unwrap();
        assert!(!out.success);
        assert!(out.digest_path.is_none());
        assert!(result.summary.contains("failed to write"));
    }
}
