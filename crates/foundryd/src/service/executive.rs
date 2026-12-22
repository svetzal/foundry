//! Operator instructions and evidence-driven follow-through share one durable journal.
mod assessment;
mod escalations;
mod findings;
mod observations;
mod recovery;
mod reply;
mod store;

pub(super) use store::Executive;
use store::Record;

use super::{FoundryService, executive_actions};
use crate::proto::{ExecutiveInvestigation, SubmitExecutiveInstructionRequest};
use foundry_sdk::{
    event::{Event, EventType},
    gateway::AgentGateway,
    payload::OpsObservedPayload,
    throttle::Throttle,
};
use std::{sync::Arc, time::Duration};
use tokio::sync::broadcast;
use tonic::Status;

impl FoundryService {
    pub(super) async fn submit_instruction(
        &self,
        req: SubmitExecutiveInstructionRequest,
    ) -> Result<ExecutiveInvestigation, Status> {
        let id = uuid::Uuid::parse_str(&req.request_id)
            .map_err(|_| Status::invalid_argument("request_id must be a UUID"))?
            .to_string();
        let authority = match req.authority.as_str() {
            "" => "investigate",
            a @ ("investigate" | "task" | "campaign" | "initiative") => a,
            _ => return Err(Status::invalid_argument("unknown executive authority")),
        };
        if req.instruction.trim().is_empty() || req.instruction.len() > 16000 {
            return Err(Status::invalid_argument(
                "instruction must contain text and fit within 16000 bytes",
            ));
        }
        if authority != "investigate" && req.project.is_empty() {
            return Err(Status::invalid_argument("delegated work requires a registered project"));
        }
        self.queue_executive(ExecutiveInvestigation {
            id,
            instruction: req.instruction,
            project: req.project,
            origin: "operator".into(),
            authority: authority.into(),
            ..Default::default()
        })
        .await
    }

    async fn queue_executive(
        &self,
        view: ExecutiveInvestigation,
    ) -> Result<ExecutiveInvestigation, Status> {
        let (receipt, created) = self
            .executive
            .edit(|records| {
                if let Some(existing) = records.iter().find(|r| r.view.id == view.id) {
                    if view.origin == "operator"
                        && (existing.view.instruction != view.instruction
                            || existing.view.project != view.project
                            || existing.view.authority != view.authority)
                    {
                        return Err(Status::already_exists(
                            "request ID belongs to a different instruction",
                        ));
                    }
                    return Ok(((existing.view.clone(), false), false));
                }
                if !view.project.is_empty() {
                    let registry = self
                        .ctx
                        .registry
                        .read()
                        .map_err(|_| Status::internal("registry lock poisoned"))?;
                    let project = registry
                        .find_project(&view.project)
                        .ok_or_else(|| Status::not_found("registered project not found"))?;
                    if project.skip.is_some() && view.authority != "investigate" {
                        return Err(Status::failed_precondition("project is skipped"));
                    }
                }
                let record = Record::queued(view);
                let receipt = record.view.clone();
                records.push(record);
                Ok(((receipt, true), true))
            })
            .await?;
        if created {
            self.announce_executive(&receipt);
            self.executive.wake.notify_one();
        }
        Ok(receipt)
    }

    fn announce_executive(&self, view: &ExecutiveInvestigation) {
        let _ = self.ctx.event_tx.send(Event::new(
            EventType::ExecutiveInvestigationUpdated,
            "system".into(),
            Throttle::Full,
            serde_json::json!({"investigation_id":view.id, "state":view.state}),
        ));
    }

    async fn persist_executive(&self, record: &Record) -> Result<(), Status> {
        let changed = self
            .executive
            .edit(|records| {
                let existing = records
                    .iter_mut()
                    .find(|r| r.view.id == record.view.id)
                    .ok_or_else(|| Status::not_found("investigation disappeared"))?;
                if existing.finding.as_ref().map(|f| (&f.detail, f.resolved, f.revision))
                    != record.finding.as_ref().map(|f| (&f.detail, f.resolved, f.revision))
                {
                    return Ok((false, false));
                }
                if existing.replies != record.replies {
                    return Err(Status::aborted(
                        "new operator evidence superseded this assessment",
                    ));
                }
                let changed = existing.view != record.view
                    || existing.dispatch_ready != record.dispatch_ready
                    || existing.probe != record.probe
                    || existing.retry_after != record.retry_after
                    || existing.diagnosed_target_failure != record.diagnosed_target_failure
                    || existing.recommended_recheck != record.recommended_recheck
                    || existing.recovery_checks != record.recovery_checks
                    || existing.retry_count != record.retry_count
                    || existing.maintenance_project != record.maintenance_project;
                if changed {
                    let sighting = existing.finding.clone();
                    *existing = record.clone();
                    existing.finding = sighting;
                }
                Ok((changed, changed))
            })
            .await?;
        if changed {
            self.announce_executive(&record.view);
        }
        Ok(())
    }

    /// Start the daemon's single investigation worker and subscribe to operational evidence.
    pub fn start_executive(&self, agent: Arc<dyn AgentGateway>) {
        let service = self.clone();
        let mut events = self.ctx.event_tx.subscribe();
        tokio::spawn(async move {
            let mut catch_up = tokio::time::interval(Duration::from_secs(60));
            catch_up.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                let received = tokio::select! {
                    _ = catch_up.tick() => {
                        if let Err(error) = service.replay_observations().await {
                            tracing::warn!(%error, "executive observation replay failed");
                        }
                        continue;
                    }
                    result = events.recv() => result,
                };
                match received {
                    Ok(event) => {
                        if let Err(error) = service.observe_executive_event(&event).await {
                            tracing::warn!(%error, "executive could not record observation");
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => tracing::warn!(
                        n,
                        "executive event subscription lagged; the journal replay will recover missed observations"
                    ),
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        let service = self.clone();
        tokio::spawn(async move {
            loop {
                if let Err(error) = service.executive_pass(agent.as_ref()).await {
                    tracing::error!(%error, "executive sweep failed");
                }
                tokio::select! {
                    () = service.executive.wake.notified() => {},
                    () = tokio::time::sleep(Duration::from_secs(60)) => {},
                }
            }
        });
    }

    async fn observe_executive_event(&self, event: &Event) -> Result<(), Status> {
        if !event.throttle.permits_mutation() {
            return Ok(());
        }
        match event.event_type {
            EventType::WorkReconcileCompleted => self.observe_reconciliation(event).await?,
            EventType::OpsObserved => {
                let evidence: OpsObservedPayload =
                    event.parse_payload().map_err(|e| Status::invalid_argument(e.to_string()))?;
                if evidence.proceed && evidence.anomaly_present {
                    for fact in evidence.events.iter().filter(|e| {
                        evidence.anomaly_ids.contains(&e.id)
                            || (evidence.anomaly_ids.is_empty()
                                && e.urgency.as_deref() == Some("P0"))
                    }) {
                        if fact.event_type == "work_reconcile_anomaly" {
                            continue; // The typed reconciliation completion owns these findings.
                        }
                        self.queue_executive(ExecutiveInvestigation {
                            id: format!("obs-{}", fact.id),
                            instruction: format!(
                                "Investigate the {} observation. {}",
                                fact.event_type,
                                fact.summary
                                    .as_deref()
                                    .unwrap_or("No summary was supplied.")
                                    .chars()
                                    .take(2000)
                                    .collect::<String>()
                            ),
                            origin: "observation".into(),
                            authority: "investigate".into(),
                            ..Default::default()
                        })
                        .await?;
                    }
                }
            }
            EventType::WorkItemSettled
            | EventType::WorkItemStarted
            | EventType::WorkItemCancelled
            | EventType::CampaignCompleted
            | EventType::InitiativeCompleted
            | EventType::CampaignEscalated
            | EventType::InitiativeSteered
            | EventType::CampaignCancelled
            | EventType::InitiativeCancelled => self.executive.wake.notify_one(),
            _ => {}
        }
        Ok(())
    }

    async fn executive_pass(&self, agent: &dyn AgentGateway) -> Result<(), Status> {
        if let Err(error) = self.retire_settled_escalations().await {
            // Best-effort: the investigations stay open and the next pass
            // tries again; assessment of the others must not wait for it.
            tracing::warn!(%error, "could not close settled escalation investigations");
        }
        for mut record in self.executive.records().await? {
            let now = foundry_sdk::time::UtcDateTime::now();
            if record.retry_after.is_some_and(|at| at > now) {
                continue;
            }
            if let Err(error) = self.advance_record(&mut record, agent).await {
                tracing::warn!(investigation=%record.view.id, %error, "executive assessment failed");
                let detail: String = error.message().chars().take(1500).collect();
                if matches!(
                    error.code(),
                    tonic::Code::Unavailable
                        | tonic::Code::DeadlineExceeded
                        | tonic::Code::Aborted
                        | tonic::Code::Internal
                ) {
                    record.retry_count = record.retry_count.saturating_add(1);
                    let delay = (1_i64 << record.retry_count.min(10)).min(360) * 60;
                    record.retry_after =
                        Some(now + foundry_sdk::time::SignedDuration::from_secs(delay));
                    let phase = if record.view.target_id.is_empty()
                        || record.diagnosed_target_failure.is_some()
                    {
                        "investigating"
                    } else {
                        "waiting"
                    };
                    record.update(
                        phase,
                        format!(
                            "Could not complete this check: {detail}. Retrying in {} minutes.",
                            delay / 60
                        ),
                    );
                } else {
                    record.update("failed", detail);
                }
                self.persist_executive(&record).await?;
            }
        }
        Ok(())
    }

    async fn follow_maintenance(&self, record: &mut Record) -> Result<(), Status> {
        if record.view.target_id.is_empty()
            && matches!(record.view.state.as_str(), "waiting" | "needs_attention")
            && let Some(project) = &record.maintenance_project
        {
            let since = record
                .view
                .updates
                .first()
                .and_then(|u| foundry_sdk::time::UtcDateTime::parse_from_rfc3339(&u.at).ok())
                .ok_or_else(|| Status::data_loss("missing investigation start time"))?;
            let path = self.work_items_path.clone();
            let project = project.clone();
            let next = tokio::task::spawn_blocking(move || {
                let ledger = foundry_sdk::work_item::WorkItemStore::load(&path)
                    .map_err(|e| Status::internal(e.to_string()))?;
                Ok::<_, Status>(
                    ledger
                        .items
                        .into_iter()
                        .filter(|i| {
                            i.project == project
                                && i.kind == foundry_sdk::work_item::WorkItemKind::Maintenance
                                && i.submitted_at >= since
                        })
                        .max_by_key(|i| i.submitted_at),
                )
            })
            .await
            .map_err(|e| Status::internal(e.to_string()))??;
            if let Some(item) = next {
                record.view.target_id.clone_from(&item.id);
                record.view.work_item_id = item.id;
                record.update(
                    "waiting",
                    format!("Following representative maintenance on {}.", item.project),
                );
                self.persist_executive(record).await?;
            }
        }
        Ok(())
    }

    async fn advance_record(
        &self,
        record: &mut Record,
        agent: &dyn AgentGateway,
    ) -> Result<(), Status> {
        self.follow_maintenance(record).await?;
        if !record.view.target_id.is_empty()
            && matches!(record.view.state.as_str(), "waiting" | "needs_attention" | "failed")
        {
            let kind = if record.view.work_item_id.is_empty() {
                record.view.authority.clone()
            } else {
                "task".to_owned()
            };
            let (state, detail) =
                executive_actions::observe(self, &kind, &record.view.target_id).await?;
            if state != "failed" {
                record.diagnosed_target_failure = None;
            }
            if state == "needs_attention"
                && kind == "campaign"
                && record.view.origin == "operator"
                && self.try_campaign_recovery(record, agent).await?
            {
                return self.persist_executive(record).await;
            }
            if state == "failed" {
                if record.diagnosed_target_failure.as_deref() == Some(&detail) {
                    return Ok(());
                }
                record.update("investigating", format!("Linked {kind} stopped: {detail}"));
                record.diagnosed_target_failure = Some(detail);
                self.persist_executive(record).await?;
            } else {
                record.update(&state, detail);
                return self.persist_executive(record).await;
            }
        }
        if !matches!(record.view.state.as_str(), "queued" | "investigating") {
            return Ok(());
        }
        if !record.dispatch_ready {
            record.update("investigating", "Checking Foundry evidence with Codex.".into());
            self.persist_executive(record).await?;
            self.assess_executive(record, agent).await?;
        }
        if record.dispatch_ready {
            let target = executive_actions::dispatch(
                self,
                &record.view.id,
                &record.view.project,
                &record.view.authority,
                &record.view.instruction,
            )
            .await?;
            if record.view.authority == "task" {
                record.view.work_item_id.clone_from(&target);
            }
            record.view.target_id.clone_from(&target);
            record.dispatch_ready = false;
            record.update(
                "waiting",
                format!("Following {} {target} through its outcome.", record.view.authority),
            );
        }
        self.persist_executive(record).await
    }
}

#[cfg(test)]
mod tests;
