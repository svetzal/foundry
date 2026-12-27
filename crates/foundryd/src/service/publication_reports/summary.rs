//! Tracker is visible outside the engineering team. Report only structured facts.
//! In particular, finding text, gate output and review notes can contain private data.

use foundry_sdk::initiative::{
    AuditClassification, DoneEvidence, Finding, Initiative, InitiativeStatus, MemberKind,
};
use foundry_sdk::{
    campaign::CampaignStore,
    event::EventType,
    recovery::RecoveryState,
    work_item::{WorkItemState, WorkItemStore},
    work_source::WorkSourceKind,
};
use std::fmt::Write as _;

// A rejected assessment has a ledger settlement but no steering history entry.
// A newer retry can come through either the initiative or its member campaign.
fn blocker(
    work: &Initiative,
    store: &CampaignStore,
    ledger: &WorkItemStore,
) -> Option<&'static str> {
    if work.recovery.as_ref().is_some_and(RecoveryState::is_pending) {
        return Some("Foundry is waiting for initiative recovery.");
    }
    if work
        .members
        .iter()
        .filter(|m| m.kind == MemberKind::Campaign)
        .filter_map(|m| store.find(&m.name))
        .any(|c| c.recovery.as_ref().is_some_and(RecoveryState::is_pending))
    {
        return Some("A campaign needs recovery before it can continue.");
    }
    let latest = ledger.items.iter().rev().find(|item| {
        item.source
            .as_ref()
            .is_some_and(|s| s.kind == WorkSourceKind::Initiative && s.reference == work.name)
            || item.campaign_name().is_some_and(|name| {
                work.members.iter().any(|m| m.kind == MemberKind::Campaign && m.name == name)
            })
    })?;
    if matches!(latest.state, WorkItemState::Failed | WorkItemState::Cancelled)
        && latest
            .started_root
            .as_ref()
            .is_some_and(|event| event.event_type == EventType::InitiativeAdvanceRequested)
    {
        return Some("Foundry could not advance the initiative. Check the latest assessment.");
    }
    None
}

pub(super) fn describe(
    initiative: &Initiative,
    findings: &[Finding],
    store: &CampaignStore,
    ledger: &WorkItemStore,
) -> (&'static str, String, Option<String>) {
    let (status, phase) = match initiative.status {
        InitiativeStatus::Completed => ("completed", "Foundry completed the initiative."),
        InitiativeStatus::Cancelled => ("failed", "Foundry cancelled this attempt."),
        InitiativeStatus::Escalated => ("blocked", "Foundry needs an owner decision."),
        _ if let Some(reason) = blocker(initiative, store, ledger) => ("blocked", reason),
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

    fn report(work: &Initiative, findings: &[Finding]) -> (&'static str, String, Option<String>) {
        describe(work, findings, &CampaignStore::default(), &WorkItemStore::default())
    }

    #[test]
    fn tracker_stays_blocked_until_both_recoveries_clear() {
        use foundry_sdk::recovery::RecoveryKind;
        let mut store: CampaignStore = serde_json::from_value(json!({
            "initiatives":[{"name":"sample","outcome":"private","projects":["app"],"status":"active","authorized_by":"owner",
                "members":[{"kind":"campaign","name":"pilot"}],"done_evidence":[]}],
            "campaigns":[{"name":"pilot","project":"app","mission":"private","authorized_by":"owner"}]
        })).unwrap();
        let at = serde_json::from_value(json!(AT)).unwrap();
        let observe = |store: &CampaignStore| {
            describe(&store.initiatives[0], &[], store, &WorkItemStore::default())
        };
        store
            .record_campaign_recovery("pilot", "c", RecoveryKind::UnmetPrecondition, "private", at)
            .unwrap();
        store
            .record_initiative_recovery("sample", "i", RecoveryKind::MissingEvidence, "private", at)
            .unwrap();
        let (status, text, _) = observe(&store);
        assert_eq!(status, "blocked");
        assert!(!text.contains("private"));
        store.recover_initiative("sample", "i", &["private".into()], at).unwrap();
        let (status, text, _) = observe(&store);
        assert_eq!(status, "blocked");
        assert!(text.contains("campaign"));
        assert!(!text.contains("private"));
        store.recover_campaign("pilot", "c", &["private".into()], at).unwrap();
        assert_eq!(observe(&store).0, "running");
    }

    #[test]
    fn a_rejected_assessment_blocks_until_related_work_resumes() {
        let mut work = staged();
        work.members
            .push(serde_json::from_value(json!({"kind":"campaign","name":"pilot"})).unwrap());
        let mut ledger: WorkItemStore = serde_json::from_value(json!({"version":1,"items":[{
            "id":"one","project":"system","kind":"workflow","lane":"campaign","origin":"private",
            "source":{"kind":"initiative","ref":"sample","cycle":0},"objective":"private",
            "submitted_at":AT,"state":"cancelled","reason":"steering rejected: private",
            "started_root":{"id":"event","event_type":"initiative_advance_requested",
                "project":"system","occurred_at":AT,"recorded_at":AT,"throttle":"full","payload":{}}
        }]}))
        .unwrap();
        let observe =
            |ledger: &WorkItemStore| describe(&work, &[], &CampaignStore::default(), ledger);
        let mut retry = ledger.items[0].clone();
        retry.id = "two".into();
        retry.state = WorkItemState::Queued;
        retry.started_root = None;
        retry.source = Some(foundry_sdk::work_source::WorkSource::campaign("other", 1));
        ledger.items.push(retry);
        let (status, text, _) = observe(&ledger);
        assert_eq!(status, "blocked");
        assert!(!text.contains("private"));
        ledger.items[1].source = Some(foundry_sdk::work_source::WorkSource::campaign("pilot", 1));
        assert_eq!(observe(&ledger).0, "running");
    }

    #[test]
    fn owner_sees_progress_without_private_finding_or_gate_text() {
        let mut work = staged();
        assert_eq!(report(&work, &[]).0, "running");
        let finding = serde_json::from_value(json!({
            "id":"1","initiative":"sample","from":{"kind":"audit","id":"1"},
            "kind":"evidence","text":"private","recorded_at":AT,
            "audit":{"intent_ref":"private","classification":"partial","project":"app",
                     "paths":["private"],"explanation":"private"}
        }))
        .unwrap();
        work.status = InitiativeStatus::Active;
        let (status, text, revision) = report(&work, &[finding]);
        assert_eq!(status, "running");
        assert!(text.contains("part of the requested behaviour"));
        assert!(text.contains("0 of 1"));
        assert!(!text.contains("private"));
        assert_eq!(revision, None);
        work.status = InitiativeStatus::Escalated;
        assert_eq!(report(&work, &[]).0, "blocked");
        work.status = InitiativeStatus::Cancelled;
        assert_eq!(report(&work, &[]).0, "failed");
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
        assert_eq!(report(&work, &[]).0, "blocked");
        work.completion_confirmation = Some(
            serde_json::from_value(json!({
                "proposal_id":"proposal","reason":"private","confirmed_at":AT,"deployment_installation":"pilot"
            }))
            .unwrap(),
        );
        assert_eq!(report(&work, &[]).0, "running");
        assert_eq!(report(&work, &[]).2, None);
        work.status = InitiativeStatus::Completed;
        let (status, summary, reported) = report(&work, &[]);
        assert_eq!(status, "completed");
        assert_eq!(reported, Some(revision));
        assert_eq!(summary.matches("1 of 1").count(), 2);
        assert!(!summary.contains("private"));
        assert!(summary.contains("Observed the reviewed revision on pilot at"));
        work.projects.push("second".into());
        assert!(!report(&work, &[]).1.contains("pilot"));
        assert_eq!(report(&work, &[]).2, None);
    }
}
