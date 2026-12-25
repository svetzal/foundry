//! Tracker is visible outside the engineering team. Report only structured facts.
//! In particular, finding text, gate output and review notes can contain private data.

use foundry_sdk::initiative::{
    AuditClassification, DoneEvidence, Finding, Initiative, InitiativeStatus,
};
use std::fmt::Write as _;

pub(super) fn describe(
    initiative: &Initiative,
    findings: &[Finding],
) -> (&'static str, String, Option<String>) {
    let (status, phase) = match initiative.status {
        InitiativeStatus::Completed => ("completed", "Foundry completed the initiative."),
        InitiativeStatus::Cancelled => ("failed", "Foundry cancelled this attempt."),
        InitiativeStatus::Escalated => ("blocked", "Foundry needs an owner decision."),
        _ if initiative.completion_confirmation.is_some() => {
            ("running", "Foundry is checking the confirmed outcome.")
        }
        _ if initiative.completion_proposal.is_some() => {
            ("blocked", "The outcome awaits owner confirmation.")
        }
        InitiativeStatus::Staged => ("running", "Foundry staged the work for assessment."),
        InitiativeStatus::Active => ("running", "Work is underway."),
    };
    let mut summary = phase.to_owned();
    if !initiative.steering_history.is_empty() {
        let _ = write!(summary, " Assessments recorded: {}.", initiative.steering_history.len());
    }
    // CampaignStore::list_findings returns the newest evidence first.
    if !findings.is_empty() {
        let _ = write!(summary, " Findings recorded: {}.", findings.len());
        if let Some(audit) = findings.iter().find_map(|finding| finding.audit.as_ref()) {
            summary.push_str(match audit.classification {
                AuditClassification::Realised => " The latest audit found the requested behaviour.",
                AuditClassification::Partial => {
                    " The latest audit found part of the requested behaviour."
                }
                AuditClassification::Absent => " The latest audit found no implementation.",
                AuditClassification::Misplaced => {
                    " The latest audit found the behaviour in the wrong place."
                }
            });
        }
    }

    let mut checks = 0;
    let mut passed = 0;
    for (index, evidence) in initiative.done_evidence.iter().enumerate() {
        if matches!(evidence, DoneEvidence::Gate { .. }) {
            checks += 1;
            let result =
                initiative.integration_results.iter().rev().find(|r| r.gate_index == index);
            if result.is_some_and(|r| {
                r.passed
                    && r.exit_code == Some(0)
                    && initiative
                        .completion_proposal
                        .as_ref()
                        .is_none_or(|p| r.snapshot == p.snapshot)
            }) {
                passed += 1;
            }
        }
    }
    if checks > 0 {
        let _ = write!(summary, " {passed} of {checks} integration checks passed.");
    }
    if let Some(proposal) = &initiative.completion_proposal {
        let affirmed = proposal.reviews.iter().filter(|review| review.affirmed).count();
        let _ = write!(
            summary,
            " Reviewers affirmed {affirmed} of {} outcomes.",
            proposal.reviews.len()
        );
    }
    let revision = confirmed_revision(initiative);
    if revision.is_some()
        && let Some(c) = &initiative.completion_confirmation
        && let Some(target) = &c.deployment_installation
    {
        let _ = write!(
            summary,
            " Observed the reviewed revision on {target} at {}.",
            c.confirmed_at.to_rfc3339()
        );
    }
    (status, summary, revision)
}

/// A report has one revision field. Never guess which repository it represents.
fn confirmed_revision(initiative: &Initiative) -> Option<String> {
    let proposal = initiative.completion_proposal.as_ref()?;
    let confirmation = initiative.completion_confirmation.as_ref()?;
    if initiative.status != InitiativeStatus::Completed || proposal.id != confirmation.proposal_id {
        return None;
    }
    reviewed_revision(initiative).map(str::to_owned)
}

pub(crate) fn reviewed_revision(initiative: &Initiative) -> Option<&str> {
    let proposal = initiative.completion_proposal.as_ref()?;
    let [repo] = proposal.snapshot.repositories.as_slice() else {
        return None;
    };
    let revision = repo.trunk.trim();
    (initiative.projects.as_slice() == std::slice::from_ref(&repo.project)
        && repo.head.trim() == revision
        && repo.status.trim().is_empty()
        && repo.diff.trim().is_empty()
        && matches!(revision.len(), 40 | 64)
        && revision.bytes().all(|byte| byte.is_ascii_hexdigit()))
    .then_some(revision)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const AT: &str = "2026-12-24T00:00:00Z";

    fn staged() -> Initiative {
        serde_json::from_value(json!({
            "name":"sample","outcome":"private","projects":["app"],
            "done_evidence":[{"kind":"gate","command":"private"}]
        }))
        .unwrap()
    }

    #[test]
    fn owner_sees_progress_without_private_finding_or_gate_text() {
        let mut work = staged();
        assert_eq!(describe(&work, &[]).0, "running");
        let finding = serde_json::from_value(json!({
            "id":"1","initiative":"sample","from":{"kind":"audit","id":"1"},
            "kind":"evidence","text":"private","recorded_at":AT,
            "audit":{"intent_ref":"private","classification":"partial","project":"app",
                     "paths":["private"],"explanation":"private"}
        }))
        .unwrap();
        work.status = InitiativeStatus::Active;
        let (status, text, revision) = describe(&work, &[finding]);
        assert_eq!(status, "running");
        assert!(text.contains("part of the requested behaviour"));
        assert!(text.contains("0 of 1"));
        assert!(!text.contains("private"));
        assert_eq!(revision, None);
        work.status = InitiativeStatus::Escalated;
        assert_eq!(describe(&work, &[]).0, "blocked");
        work.status = InitiativeStatus::Cancelled;
        assert_eq!(describe(&work, &[]).0, "failed");
    }

    #[test]
    fn only_completed_and_confirmed_single_repository_work_identifies_a_revision() {
        let mut work = staged();
        let revision = "a".repeat(40);
        let snapshot = json!({"repositories":[{
            "project":"app","trunk":revision,"head":revision,"root":"private",
            "registry":"private","status":"","diff":""}],"intent_revision":"i","policy_hash":"p"});
        work.integration_results.push(
            serde_json::from_value(json!({
                "id":"1","gate_index":0,"host":"private","command":"private","snapshot":snapshot,
                "passed":true,"exit_code":0,"report":"private","artifacts":[],"recorded_at":AT
            }))
            .unwrap(),
        );
        work.completion_proposal = Some(
            serde_json::from_value(json!({
                "id":"proposal","snapshot":snapshot,"proposed_at":AT,
                "reviews":[{"statement":"private","affirmed":true,"evidence":["private"]}]
            }))
            .unwrap(),
        );
        assert_eq!(describe(&work, &[]).0, "blocked");
        work.completion_confirmation = Some(
            serde_json::from_value(json!({
                "proposal_id":"proposal","reason":"private","confirmed_at":AT,"deployment_installation":"pilot"
            }))
            .unwrap(),
        );
        assert_eq!(describe(&work, &[]).0, "running");
        assert_eq!(describe(&work, &[]).2, None);
        work.status = InitiativeStatus::Completed;
        let (status, summary, reported) = describe(&work, &[]);
        assert_eq!(status, "completed");
        assert_eq!(reported, Some(revision));
        assert_eq!(summary.matches("1 of 1").count(), 2);
        assert!(!summary.contains("private"));
        assert!(summary.contains("Observed the reviewed revision on pilot at"));
        work.projects.push("second".into());
        assert!(!describe(&work, &[]).1.contains("pilot"));
        assert_eq!(describe(&work, &[]).2, None);
    }
}
