//! Feed a delegated campaign its own settled cycle evidence through native recovery.
use super::{
    CampaignStatus, CampaignStore, FoundryService, Status, WorkItemKind, WorkItemState,
    WorkItemStore, campaign_ops, internal, work_item_ops,
};
use crate::proto::RecoverRequest;
use crate::service::{recovery_ops, spawn_workflow};
use foundry_sdk::recovery::RecoveryKind;
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::service) struct RecoveryCandidate {
    pub(in crate::service) recovery_id: String,
    pub(in crate::service) request: String,
    pub(in crate::service) evidence: String,
    target: String,
    project: String,
    owner: String,
}

fn candidate(
    store: &CampaignStore,
    items: &WorkItemStore,
    target: &str,
    project: &str,
) -> Option<RecoveryCandidate> {
    let campaign = store.find(target)?;
    let owner = campaign.authorized_by.as_deref()?.strip_prefix("Executive instruction ")?;
    uuid::Uuid::parse_str(owner).ok()?;
    if campaign.project != project
        || campaign.initiative.is_some()
        || campaign.status != CampaignStatus::Active
        || campaign.open_escalation.is_some()
        || campaign.cycles_completed >= campaign.budget.max_cycles
        || campaign_ops::find_campaign_work_in_flight(target, items, &[]).is_some()
    {
        return None;
    }
    let recovery = campaign
        .recovery
        .as_ref()
        .filter(|r| r.is_pending() && r.kind == RecoveryKind::MissingEvidence)?;
    let cycle = campaign.objective_history.last()?.cycle;
    if cycle != campaign.cycles_completed {
        return None;
    }
    let words = recovery
        .detail
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>();
    if !words
        .windows(2)
        .any(|pair| pair[0].eq_ignore_ascii_case("cycle") && pair[1].parse::<u64>() == Ok(cycle))
    {
        return None;
    }
    let item = items
        .items
        .iter()
        .filter(|item| {
            item.project == project
                && item.kind == WorkItemKind::CampaignCycle
                && item.campaign_name() == Some(target)
                && item.campaign_cycle() == Some(cycle)
        })
        .max_by_key(|item| item.submitted_at)?;
    if !matches!(item.state, WorkItemState::Landed | WorkItemState::Failed)
        || item.settled_at.is_none()
    {
        return None;
    }
    let disposition = item.disposition.as_ref();
    let evidence = format!(
        "Campaign {target}, project {project}, cycle {cycle}, work item {} settled {}. Recorded reason: {}. Reviewer verdict: {}. Landed commit: {}. Preservation ref: {}.",
        item.id,
        item.state.tag(),
        item.reason,
        disposition.and_then(|d| d.verdict.as_deref()).unwrap_or("none recorded"),
        disposition.and_then(|d| d.landed_commit.as_deref()).unwrap_or("none recorded"),
        disposition
            .and_then(|d| d.preservation_ref.as_deref())
            .unwrap_or("none recorded")
    );
    Some(RecoveryCandidate {
        recovery_id: recovery.id.clone(),
        request: recovery.detail.clone(),
        evidence,
        target: target.to_owned(),
        project: project.to_owned(),
        owner: owner.to_owned(),
    })
}

pub(in crate::service) async fn recovery_candidate(
    service: &FoundryService,
    authority: &str,
    target: &str,
    project: &str,
) -> Result<Option<RecoveryCandidate>, Status> {
    if authority != "campaign" {
        return Ok(None);
    }
    let (ledger, target, project) =
        (service.work_items_path.clone(), target.to_owned(), project.to_owned());
    service
        .campaign_operation(move |path, _| {
            Ok(candidate(
                &CampaignStore::load(path).map_err(internal)?,
                &work_item_ops::load_store(&ledger)?,
                &target,
                &project,
            ))
        })
        .await
}

fn accept(
    path: &Path,
    ledger: &Path,
    expected: &RecoveryCandidate,
    receipt_id: &str,
) -> Result<recovery_ops::Recheck, Status> {
    let guard = CampaignStore::lock_exclusive(path).map_err(internal)?;
    let current = candidate(
        &guard.store,
        &work_item_ops::load_store(ledger)?,
        &expected.target,
        &expected.project,
    );
    if expected.owner != receipt_id || current.as_ref() != Some(expected) {
        return Err(Status::failed_precondition(
            "The delegated campaign, authority or cycle evidence changed before recheck.",
        ));
    }
    recovery_ops::campaign_locked(
        guard,
        &RecoverRequest {
            name: expected.target.clone(),
            recovery_id: expected.recovery_id.clone(),
            evidence: vec![expected.evidence.clone()],
        },
    )
}

pub(in crate::service) async fn recheck(
    service: &FoundryService,
    expected: &RecoveryCandidate,
    receipt_id: &str,
) -> Result<(), Status> {
    let (ledger, expected, receipt_id) =
        (service.work_items_path.clone(), expected.clone(), receipt_id.to_owned());
    let checked = service
        .campaign_operation(move |path, _| accept(path, &ledger, &expected, &receipt_id))
        .await?;
    spawn_workflow(checked.fact, &service.ctx);
    if let Some(event) = checked.advance {
        spawn_workflow(event, &service.ctx);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use foundry_sdk::work_item::{WorkItem, WorkItemSpec, WorkLane};
    use foundry_sdk::work_source::WorkSource;
    use serde_json::json;

    #[test]
    fn recheck_refuses_a_different_owner_a_paused_campaign_or_superseded_request() {
        let home = foundry_sdk::test_support::MemoryDir::new();
        let path = home.path().join("campaigns.json");
        let ledger = home.path().join("work-items.json");
        let owner = "4cddeef3-a864-4e75-a447-2241ce026745";
        let at = "2026-12-01T00:00:00Z".parse().unwrap();
        let mut store = CampaignStore::default();
        store.campaigns.push(
            serde_json::from_value(json!({
                "name":"c","project":"p","mission":"ship","status":"active",
                "authorized_by":format!("Executive instruction {owner}"),"budget":{"max_cycles":2},
                "cycles_completed":1, "objective_history":[{"cycle":1,"objective":"verify charter"}]
            }))
            .unwrap(),
        );
        store
            .record_campaign_recovery(
                "c",
                "first",
                RecoveryKind::MissingEvidence,
                "What happened to cycle 1?",
                at,
            )
            .unwrap();
        let mut items = WorkItemStore::default();
        let mut item = WorkItem::submitted(
            WorkItemSpec {
                project: "p".into(),
                objective: "verify charter".into(),
                kind: WorkItemKind::CampaignCycle,
                lane: WorkLane::Campaign,
                origin: "campaign".into(),
                trace_id: None,
            },
            at,
        )
        .with_source(Some(WorkSource::campaign("c", 1)));
        item.settle_failed("charter check failed", at);
        items.upsert(item);
        items.save(&ledger).unwrap();
        store.save(&path).unwrap();
        let first = candidate(&store, &items, "c", "p").unwrap();
        assert!(candidate(&store, &items, "c", "another-project").is_none());
        assert!(accept(&path, &ledger, &first, "another-owner").is_err());
        store.find_mut("c").unwrap().pause();
        store.save(&path).unwrap();
        assert!(accept(&path, &ledger, &first, owner).is_err());
        store.find_mut("c").unwrap().status = CampaignStatus::Active;
        store
            .record_campaign_recovery(
                "c",
                "superseding",
                RecoveryKind::MissingEvidence,
                "What result did cycle 1 record?",
                at,
            )
            .unwrap();
        store.save(&path).unwrap();
        assert!(accept(&path, &ledger, &first, owner).is_err());
        let now = candidate(&store, &items, "c", "p").unwrap();
        assert_eq!(first.evidence, now.evidence);
        let result = accept(&path, &ledger, &now, owner).unwrap();
        assert!(result.advance.is_some());
        assert!(accept(&path, &ledger, &now, owner).is_err());
        let reloaded = CampaignStore::load(&path).unwrap();
        let campaign = reloaded.find("c").unwrap();
        assert_eq!(campaign.cycles_completed, 1);
        assert_eq!(campaign.budget.max_cycles, 2);
        assert_eq!(
            campaign.recovery.as_ref().unwrap().resolution.as_ref().unwrap().evidence,
            [now.evidence]
        );
        assert_eq!(WorkItemStore::load(&ledger).unwrap().items.len(), 1);
    }
}
