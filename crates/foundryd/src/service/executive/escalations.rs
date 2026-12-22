//! Close an investigation of a campaign escalation nobody waits on any more.
//!
//! The ops digest turns each `campaign_escalated` event into an observation
//! with the event's own id, and the executive opens `obs-<that id>` for it.
//! The campaign's owner answers on the campaign, not on the investigation, so
//! the investigation is closed here, from the event log and the campaign store.
use std::collections::BTreeSet;

use super::{FoundryService, store::Record};
use foundry_sdk::campaign::{
    CampaignStore,
    escalation::{EscalationEvent, find_escalation_events},
};
use tonic::Status;

fn internal(e: impl std::fmt::Display) -> Status {
    Status::internal(e.to_string())
}

/// The id of the event `record` investigates, when nothing but that event
/// keeps it open. An operator's reply, linked work, or an awaited maintenance
/// run keeps it out of reach.
fn observed_event(record: &Record) -> Option<&str> {
    let view = &record.view;
    let untouched = view.origin == "observation"
        && view.state != "completed"
        && view.target_id.is_empty()
        && view.work_item_id.is_empty()
        && record.finding.is_none()
        && record.replies.is_empty()
        && record.maintenance_project.is_none()
        && !record.dispatch_ready;
    view.id.strip_prefix("obs-").filter(|_| untouched)
}

impl FoundryService {
    /// Complete every untouched investigation of an escalation that is no
    /// longer its campaign's current one.
    pub(super) async fn retire_settled_escalations(&self) -> Result<(), Status> {
        let ids: BTreeSet<String> = self
            .executive
            .records()
            .await?
            .iter()
            .filter_map(|record| observed_event(record).map(str::to_owned))
            .collect();
        let escalations = self.observed_escalations(ids).await?;
        if escalations.is_empty() {
            return Ok(());
        }
        let path = self.campaigns_path.clone();
        let campaigns = tokio::task::spawn_blocking(move || CampaignStore::load(&path))
            .await
            .map_err(internal)?
            .map_err(internal)?;
        let settled: Vec<(String, String)> = escalations
            .into_iter()
            .filter_map(|(id, escalation)| {
                let campaign = campaigns.find(&escalation.campaign)?;
                Some((id, escalation.settled_by(campaign)?))
            })
            .collect();
        if settled.is_empty() {
            return Ok(());
        }
        let closed = self
            .executive
            .edit(|records| {
                let mut closed = Vec::new();
                for record in records {
                    let why = observed_event(record).and_then(|event| {
                        settled.iter().find(|(id, _)| id == event).map(|(_, why)| why)
                    });
                    if let Some(why) = why {
                        record.update("completed", format!("Closed without an answer: {why}."));
                        closed.push(record.view.clone());
                    }
                }
                let changed = !closed.is_empty();
                Ok((closed, changed))
            })
            .await?;
        for view in &closed {
            self.announce_executive(view);
        }
        Ok(())
    }

    /// Which of the event `ids` are campaign escalations. The event log is
    /// read only for ids not looked up before in this daemon process.
    async fn observed_escalations(
        &self,
        ids: BTreeSet<String>,
    ) -> Result<Vec<(String, EscalationEvent)>, Status> {
        let mut known = self.executive.escalations.lock().await;
        let unknown: BTreeSet<String> =
            ids.iter().filter(|id| !known.contains_key(*id)).cloned().collect();
        if !unknown.is_empty() {
            let events_dir = self.events_dir.clone();
            let (unknown, mut found) = tokio::task::spawn_blocking(move || {
                let found = find_escalation_events(&events_dir, &unknown)?;
                Ok::<_, foundry_sdk::work_item_events::EventLogReadError>((unknown, found))
            })
            .await
            .map_err(internal)?
            .map_err(internal)?;
            for id in unknown {
                let escalation = found.remove(&id);
                known.insert(id, escalation);
            }
        }
        Ok(ids
            .into_iter()
            .filter_map(|id| {
                let escalation = known.get(&id).cloned().flatten()?;
                Some((id, escalation))
            })
            .collect())
    }
}
